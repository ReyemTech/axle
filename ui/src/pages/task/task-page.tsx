import { useState, useSyncExternalStore } from "react";
import { taskPost, useChildren, useMergeStatus, useTask } from "@/api/task";
import { HeadActions, type HeadAction } from "@/components/patterns/head-actions";
import { PageHead } from "@/components/patterns/page-head";
import { Shell } from "@/components/patterns/shell";
import { TabPanels } from "@/components/patterns/tab-panels";
import { Facts } from "./facts";
import { Dispatch, Merge, Wake } from "./modals-delivery";
import { Answer, ApprovePlan, RequestChanges, ReviewSpecChange } from "./modals-plan";
import {
  CancelTask,
  DeclineRequest,
  Details,
  ForceRelease,
  Handoff,
  Links,
  Message,
  MoveToBacklog,
} from "./modals-task";
import {
  ChildrenPanel,
  DeliveryPanel,
  NotFound,
  PlanPanel,
  QuestionPanel,
  RelatedPanel,
  ThreadPanel,
  agentName,
} from "./panels";
import { actionsFor, taskState, type ActionId, type MergeStatus, type TaskDetail } from "./state";
import { useTaskWrite } from "./write";

/** The page's width decides one column with tabs (a phone) or the content and a rail. */
const WIDE = "(min-width: 820px)";
function useWide(): boolean {
  return useSyncExternalStore(
    (change) => {
      const q = window.matchMedia(WIDE);
      q.addEventListener("change", change);
      return () => q.removeEventListener("change", change);
    },
    () => window.matchMedia(WIDE).matches
  );
}

/** The modals an action opens; every other action runs at once. */
const MODALS = new Set<ActionId>([
  "decline_request",
  "dispatch",
  "wake",
  "details",
  "links",
  "backlog",
  "message",
  "force_release",
  "handoff",
  "approve_plan",
  "request_changes",
  "spec_change",
  "answer",
  "merge",
  "cancel",
]);

/** The task's short id, as the server writes it (`domain::short_id`): its last 8 digits. */
export const shortId = (id: string) => `axl-${id.replace(/-/g, "").slice(-8).toLowerCase()}`;

/** The one-step writes, each with its toast and, where the API can, Undo. */
function useOneSteps(id: string, d: TaskDetail | undefined, merge: MergeStatus | undefined) {
  const toBacklog = () => taskPost("/v1/operator/tasks/{id}/backlog", id);
  // Start opens a backlog parent's backlog subtree too, which one Move to backlog cannot
  // put back (it refuses a parent with started children): Undo only for a lone task.
  const children = useChildren(id);
  const lone =
    children.data !== undefined && !children.data.tasks.some((c) => c.status === "backlog");
  const pr = d?.prs.find((p) => p.state === "open" && p.number != null);
  const pause = (paused: boolean) => () =>
    taskPost("/v1/operator/tasks/{id}/auto-merge", id, { pr: pr?.number, repo: pr?.repo, paused });
  const w = {
    start: useTaskWrite(id, {
      run: () => taskPost("/v1/operator/tasks/{id}/start", id),
      success: "Started",
      failure: "Could not start",
      ...(lone ? { undo: toBacklog } : {}),
    }),
    plan_this: useTaskWrite(id, {
      run: () => taskPost("/v1/operator/tasks/{id}/plan-this", id),
      success: "Sent to be planned",
      failure: "Could not send it to be planned",
      undo: toBacklog,
    }),
    ack: useTaskWrite(id, {
      run: () => taskPost("/v1/operator/tasks/{id}/ack", id),
      success: "Acked",
      failure: "Could not ack",
    }),
    recheck: useTaskWrite(id, {
      run: () => taskPost("/v1/operator/tasks/{id}/recheck", id),
      success: "Rechecking the PR",
      failure: "Could not recheck",
    }),
    approve_request: useTaskWrite(id, {
      run: () =>
        taskPost("/v1/operator/tasks/{id}/request/approve", id, { version: d?.task.version }),
      success: "Request approved",
      failure: "Could not approve the request",
    }),
    pause_auto_merge: useTaskWrite(id, {
      run: pause(true),
      success: "Auto-merge paused",
      failure: "Could not pause auto-merge",
      undo: pause(false),
    }),
    resume_auto_merge: useTaskWrite(id, {
      run: pause(false),
      success: "Auto-merge resumed",
      failure: "Could not resume auto-merge",
      undo: pause(true),
    }),
    cancel_handoff: useTaskWrite(id, {
      run: () => taskPost("/v1/operator/tasks/{id}/handoff/cancel", id),
      success: "Handoff cancelled",
      failure: "Could not cancel the handoff",
    }),
    copy_id: useTaskWrite(id, {
      run: () => navigator.clipboard.writeText(shortId(id)),
      success: `Copied ${shortId(id)}`,
      failure: "Could not copy the task id",
    }),
    cancel_continuation: useTaskWrite(id, {
      run: () =>
        taskPost("/v1/operator/tasks/{id}/limit-continue/cancel", id, {
          wait_id: d?.limit_continue?.wait_id,
        }),
      success: "Continuation cancelled",
      failure: "Could not cancel the continuation",
    }),
  };
  return (a: ActionId) => {
    if (a in w) {
      w[a as keyof typeof w].mutate(undefined);
    } else if (a === "open_blocker" && d?.task.block?.waiting_task_id) {
      window.location.assign(`/ui/tasks/${d.task.block.waiting_task_id}`);
    } else if (a === "open_failing") {
      const failing = merge?.prs.find((p) => /fail/i.test(p.state)) ?? merge?.prs[0];
      if (failing) window.open(`${failing.url}/checks`, "_blank", "noopener,noreferrer");
    }
  };
}

/** `/ui/tasks/{id}`: one task, the actions valid in its state, and its read-only panels. */
export function TaskPage({ id }: { id: string }) {
  const task = useTask(id);
  const d = task.data;
  const delivering = d?.task.status === "review" || d?.task.status === "delivering";
  const mergeQuery = useMergeStatus(id, delivering && d.prs.length > 0);
  const merge = mergeQuery.data;
  const [modal, setModal] = useState<ActionId | null>(null);
  const run = useOneSteps(id, d, merge);
  const wide = useWide();

  if (task.error)
    return (
      <Shell>
        <NotFound message={task.error.message} />
      </Shell>
    );
  if (!d)
    return (
      <Shell>
        <p className="text-body text-muted" role="status">
          Loading the task…
        </p>
      </Shell>
    );

  const state = taskState(d, merge);
  const actions: HeadAction[] = actionsFor(state, d).map((a) => ({
    label: a.label,
    ...(a.primary ? { primary: true } : {}),
    ...(a.more ? { more: true } : {}),
    ...(a.danger ? { danger: true } : {}),
    ...(a.separator ? { separator: true } : {}),
    onSelect: () => (MODALS.has(a.id) ? setModal(a.id) : run(a.id)),
  }));
  const close = () => setModal(null);
  const m = (a: ActionId) => ({ id, open: modal === a, onClose: close });
  const main = (
    <>
      <QuestionPanel d={d} />
      <ThreadPanel d={d} id={id} />
    </>
  );
  const plan = <PlanPanel d={d} waiting={state === "plan_waiting"} />;
  const rail = (
    <>
      <DeliveryPanel d={d} merge={merge} />
      <ChildrenPanel id={id} />
      <RelatedPanel d={d} />
    </>
  );

  return (
    <Shell>
      <PageHead
        title={d.task.title}
        facts={<Facts d={d} state={state} merge={merge} />}
        actions={<HeadActions actions={actions} />}
      />
      {wide ? (
        <div className="grid grid-cols-[minmax(0,1fr)_minmax(260px,340px)] gap-xl">
          <div className="flex flex-col gap-lg">
            {plan}
            {main}
          </div>
          <div className="flex flex-col gap-lg">{rail}</div>
        </div>
      ) : (
        <TabPanels
          label="Task panels"
          tabs={[
            {
              value: "thread",
              label: "Thread",
              content: (
                <div className="flex flex-col gap-lg">
                  {main}
                  <ChildrenPanel id={id} />
                  <RelatedPanel d={d} />
                </div>
              ),
            },
            ...(d.plan ? [{ value: "plan", label: "Plan", content: plan }] : []),
            {
              value: "delivery",
              label: "Delivery",
              content: <DeliveryPanel d={d} merge={merge} />,
            },
          ]}
        />
      )}
      {/* Each modal mounts only while open, so its fields start from the task as it is now. */}
      {modal === "approve_plan" ? <ApprovePlan {...m("approve_plan")} d={d} /> : null}
      {modal === "request_changes" ? <RequestChanges {...m("request_changes")} d={d} /> : null}
      {modal === "spec_change" ? <ReviewSpecChange {...m("spec_change")} d={d} /> : null}
      {modal === "answer" ? <Answer {...m("answer")} d={d} /> : null}
      {modal === "merge" ? <Merge {...m("merge")} merge={merge} /> : null}
      {modal === "wake" ? <Wake {...m("wake")} d={d} /> : null}
      {modal === "dispatch" ? <Dispatch {...m("dispatch")} /> : null}
      {modal === "details" ? <Details {...m("details")} d={d} /> : null}
      {modal === "links" ? <Links {...m("links")} d={d} /> : null}
      {modal === "force_release" ? <ForceRelease {...m("force_release")} /> : null}
      {modal === "backlog" ? <MoveToBacklog {...m("backlog")} /> : null}
      {modal === "handoff" ? <Handoff {...m("handoff")} d={d} /> : null}
      {modal === "message" ? (
        <Message {...m("message")} d={d} agent={agentName(d, d.task.owner_agent_id)} />
      ) : null}
      {modal === "decline_request" ? <DeclineRequest {...m("decline_request")} d={d} /> : null}
      {modal === "cancel" ? <CancelTask {...m("cancel")} /> : null}
    </Shell>
  );
}
