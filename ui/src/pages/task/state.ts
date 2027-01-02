// The State-Driven Actions Rule for the task page: one state read from the task (and, in
// review or delivering, its merge status), and the actions valid in it. The table is in
// docs/superpowers/specs/2027-01-02-task-page-brief.md ("State to actions").
import type { components } from "@/api/schema";

export type TaskDetail = components["schemas"]["TaskDetail"];
export type MergeStatus = components["schemas"]["MergeStatusView"];

export type TaskState =
  | "requested"
  | "backlog"
  | "open"
  | "planning"
  | "plan_waiting"
  | "spec_change"
  | "working"
  | "blocked_on_you"
  | "blocked_on_task"
  | "blocked_other"
  | "in_pr_ready"
  | "in_pr_failing"
  | "in_pr_waiting"
  | "done"
  | "cancelled";

/** Every action the head card can offer; the page maps each to a modal or a write. */
export type ActionId =
  | "approve_request"
  | "decline_request"
  | "start"
  | "plan_this"
  | "dispatch"
  | "wake"
  | "details"
  | "links"
  | "backlog"
  | "message"
  | "force_release"
  | "handoff"
  | "cancel_handoff"
  | "cancel_continuation"
  | "approve_plan"
  | "request_changes"
  | "spec_change"
  | "answer"
  | "open_blocker"
  | "merge"
  | "recheck"
  | "pause_auto_merge"
  | "resume_auto_merge"
  | "open_failing"
  | "ack"
  | "copy_id"
  | "cancel";

export const LABELS: Record<ActionId, string> = {
  approve_request: "Approve request",
  decline_request: "Decline request…",
  start: "Start",
  plan_this: "Plan this",
  dispatch: "Dispatch…",
  wake: "Wake…",
  details: "Details…",
  links: "Links and parent…",
  backlog: "Move to backlog…",
  message: "Message this agent",
  force_release: "Force release…",
  handoff: "Hand off session…",
  cancel_handoff: "Cancel handoff",
  cancel_continuation: "Cancel continuation",
  approve_plan: "Approve plan…",
  request_changes: "Request changes…",
  spec_change: "Review spec change…",
  answer: "Answer…",
  open_blocker: "Open the blocking task",
  merge: "Merge…",
  recheck: "Recheck",
  pause_auto_merge: "Pause auto-merge",
  resume_auto_merge: "Resume auto-merge",
  open_failing: "Open the failing check",
  ack: "Ack",
  copy_id: "Copy task id",
  cancel: "Cancel task…",
};

/**
 * Whether Merge can run now: the stack is ready, or a stopped run still has ready PRs at
 * the bottom (the owner may retry it: `start_owner_merge`).
 */
export const mergeable = (m: MergeStatus | undefined): boolean =>
  m !== undefined && (m.state === "ready" || (m.state === "stopped" && m.ready > 0));

const failing = (m: MergeStatus | undefined) =>
  (m?.prs ?? []).some((p) => /fail/i.test(p.state)) || /fail/i.test(m?.holding ?? "");

/** The one state the page acts on. */
export function taskState(d: TaskDetail, merge?: MergeStatus): TaskState {
  const t = d.task;
  switch (t.status) {
    case "requested":
    case "backlog":
    case "open":
    case "done":
    case "cancelled":
      return t.status;
    case "planning":
      return t.plan_state === "submitted" ? "plan_waiting" : "planning";
    case "blocked": {
      const on = t.block?.waiting_on;
      if (on === "human" || (on == null && t.ask)) return "blocked_on_you";
      if (on === "task" && t.block?.waiting_task_id) return "blocked_on_task";
      return "blocked_other";
    }
    case "review":
    case "delivering":
      if (mergeable(merge)) return "in_pr_ready";
      if (failing(merge)) return "in_pr_failing";
      return "in_pr_waiting";
    default:
      // claimed, and a status this build does not know: treat it as held work.
      return d.pending_spec_change ? "spec_change" : "working";
  }
}

interface Row {
  primary?: ActionId;
  visible: ActionId[];
  more: ActionId[];
}

/** What `taskState` leaves to the detail: a question, a PR, a session, a plan-only claim. */
function row(state: TaskState, d: TaskDetail): Row {
  const t = d.task;
  // A Plan this claim may go back to the backlog while it is planned; other held work may not.
  const planOnly = t.status === "planning" && t.plan_only;
  const backlog: ActionId[] = planOnly ? ["backlog"] : [];
  const pr = d.prs.find((p) => p.state === "open" && p.number != null);
  const autoMerge: ActionId[] = pr
    ? [pr.auto_merge_paused ? "resume_auto_merge" : "pause_auto_merge"]
    : [];
  switch (state) {
    case "requested":
      return { primary: "approve_request", visible: ["decline_request"], more: ["details"] };
    case "backlog":
      return { primary: "start", visible: ["plan_this"], more: ["details", "links"] };
    case "open":
      return { primary: "dispatch", visible: ["wake"], more: ["details", "links", "backlog"] };
    case "planning":
      return {
        visible: ["message"],
        more: ["details", "wake", "force_release", "handoff", ...backlog],
      };
    case "plan_waiting":
      return {
        primary: "approve_plan",
        visible: ["request_changes"],
        more: ["details", "message", "force_release", ...backlog],
      };
    case "spec_change":
      return {
        primary: "spec_change",
        visible: ["message"],
        more: ["details", "force_release", "handoff"],
      };
    case "working":
      return {
        primary: "message",
        visible: ["force_release"],
        more: ["details", "wake", "links", "handoff"],
      };
    case "blocked_on_you":
      return t.question_revision != null
        ? {
            primary: "answer",
            visible: ["force_release"],
            more: ["details", "wake", "message"],
          }
        : { primary: "message", visible: ["force_release"], more: ["details", "wake"] };
    case "blocked_on_task":
      return { primary: "open_blocker", visible: [], more: ["details", "links", "force_release"] };
    case "blocked_other":
      return { primary: "message", visible: ["force_release"], more: ["details", "wake"] };
    case "in_pr_ready":
      return {
        primary: "merge",
        visible: ["recheck", ...autoMerge],
        more: ["details", "links", "message", "force_release"],
      };
    case "in_pr_failing":
      return {
        primary: "open_failing",
        visible: ["recheck"],
        more: ["details", "wake", "force_release"],
      };
    case "in_pr_waiting":
      return pr
        ? {
            primary: "recheck",
            visible: autoMerge,
            more: ["details", "links", "message", "force_release"],
          }
        : {
            primary: "message",
            visible: [],
            more: ["details", "links", "force_release"],
          };
    case "done":
      return { ...(t.acked_at ? {} : { primary: "ack" as const }), visible: [], more: ["details"] };
    case "cancelled":
      return { visible: [], more: ["details"] };
  }
}

export interface PlannedAction {
  id: ActionId;
  label: string;
  primary?: boolean;
  more?: boolean;
  danger?: boolean;
  separator?: boolean;
}

/** The head card's actions, in order: primary, the visible ones, then More actions. */
export function actionsFor(state: TaskState, d: TaskDetail): PlannedAction[] {
  const r = row(state, d);
  // Without a holder there is nobody to message or hand off from.
  const valid = (a: ActionId) =>
    a === "handoff"
      ? d.task.owner_session_id != null
      : a !== "message" || d.task.owner_agent_id != null;
  const primary = r.primary && valid(r.primary) ? r.primary : undefined;
  const more = r.more.filter(valid);
  // A live handoff is cancelled, not asked for again.
  const swapped = d.handoff ? more.map((a) => (a === "handoff" ? "cancel_handoff" : a)) : more;
  if (d.limit_continue) swapped.push("cancel_continuation");
  swapped.push("copy_id");
  const out: PlannedAction[] = [];
  if (primary) out.push({ id: primary, label: LABELS[primary], primary: true });
  for (const id of r.visible.filter(valid)) out.push({ id, label: LABELS[id] });
  for (const id of swapped) out.push({ id, label: LABELS[id], more: true });
  if (state !== "done" && state !== "cancelled")
    out.push({ id: "cancel", label: LABELS.cancel, more: true, danger: true, separator: true });
  return out;
}

/** The state in words and its signal aspect, for the fact line. */
export function stateWords(state: TaskState): {
  label: string;
  aspect: "red" | "green" | "amber" | "neutral";
} {
  const words: Record<TaskState, [string, "red" | "green" | "amber" | "neutral"]> = {
    requested: ["requested", "amber"],
    backlog: ["backlog", "neutral"],
    open: ["open", "neutral"],
    planning: ["planning", "red"],
    plan_waiting: ["plan awaiting you", "amber"],
    spec_change: ["spec change awaiting you", "amber"],
    working: ["claimed", "red"],
    blocked_on_you: ["blocked on you", "red"],
    blocked_on_task: ["blocked on a task", "red"],
    blocked_other: ["blocked", "red"],
    in_pr_ready: ["in PR, ready to merge", "amber"],
    in_pr_failing: ["in PR, CI failing", "red"],
    in_pr_waiting: ["in PR", "amber"],
    done: ["done", "green"],
    cancelled: ["cancelled", "neutral"],
  };
  const [label, aspect] = words[state];
  return { label, aspect };
}
