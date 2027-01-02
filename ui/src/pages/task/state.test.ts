import { describe, expect, it } from "vitest";
import { PLAN, PR, detail, held, mergeStatus } from "./fixtures";
import { actionsFor, stateWords, taskState, type TaskDetail, type TaskState } from "./state";

/** The head card as the table reads: primary | visible | more (Cancel shown as is). */
function card(d: TaskDetail, merge?: Parameters<typeof taskState>[1]) {
  const state = taskState(d, merge);
  const a = actionsFor(state, d);
  return {
    state,
    primary: a.find((x) => x.primary)?.label ?? null,
    visible: a.filter((x) => !x.primary && !x.more).map((x) => x.label),
    more: a.filter((x) => x.more).map((x) => x.label),
  };
}

const CANCEL = "Cancel task…";
const COPY = "Copy task id";

describe("the task page's state-to-actions table", () => {
  const rows: [
    string,
    TaskDetail,
    ReturnType<typeof mergeStatus> | undefined,
    ReturnType<typeof card>,
  ][] = [
    [
      "requested",
      detail({ status: "requested" }),
      undefined,
      {
        state: "requested",
        primary: "Approve request",
        visible: ["Decline request…"],
        more: ["Details…", COPY, CANCEL],
      },
    ],
    [
      "backlog",
      detail({ status: "backlog" }),
      undefined,
      {
        state: "backlog",
        primary: "Start",
        visible: ["Plan this"],
        more: ["Details…", "Links and parent…", COPY, CANCEL],
      },
    ],
    [
      "open",
      detail(),
      undefined,
      {
        state: "open",
        primary: "Dispatch…",
        visible: ["Wake…"],
        more: ["Details…", "Links and parent…", "Move to backlog…", COPY, CANCEL],
      },
    ],
    [
      "planning",
      held({ status: "planning", plan_state: "drafting", requires_plan: true }),
      undefined,
      {
        state: "planning",
        primary: null,
        visible: ["Message this agent"],
        more: ["Details…", "Wake…", "Force release…", "Hand off session…", COPY, CANCEL],
      },
    ],
    [
      "plan waiting",
      held({ status: "planning", plan_state: "submitted", requires_plan: true }, { plan: PLAN }),
      undefined,
      {
        state: "plan_waiting",
        primary: "Approve plan…",
        visible: ["Request changes…"],
        more: ["Details…", "Message this agent", "Force release…", COPY, CANCEL],
      },
    ],
    [
      "spec change",
      held(
        { status: "claimed" },
        {
          pending_spec_change: {
            proposal: "e1",
            at: "2027-01-02T09:00:00Z",
            reason: "r",
            proposed: [],
            current: [],
          },
        }
      ),
      undefined,
      {
        state: "spec_change",
        primary: "Review spec change…",
        visible: ["Message this agent"],
        more: ["Details…", "Force release…", "Hand off session…", COPY, CANCEL],
      },
    ],
    [
      "working",
      held({ status: "claimed" }),
      undefined,
      {
        state: "working",
        primary: "Message this agent",
        visible: ["Force release…"],
        more: ["Details…", "Wake…", "Links and parent…", "Hand off session…", COPY, CANCEL],
      },
    ],
    [
      "blocked on you",
      held({
        status: "blocked",
        ask: "Which token?",
        question_revision: 1,
        block: { reason: "403", waiting_on: "human" },
      }),
      undefined,
      {
        state: "blocked_on_you",
        primary: "Answer…",
        visible: ["Force release…"],
        more: ["Details…", "Wake…", "Message this agent", COPY, CANCEL],
      },
    ],
    [
      "blocked on you, no question",
      held({ status: "blocked", block: { reason: "403", waiting_on: "human" } }),
      undefined,
      {
        state: "blocked_on_you",
        primary: "Message this agent",
        visible: ["Force release…"],
        more: ["Details…", "Wake…", COPY, CANCEL],
      },
    ],
    [
      "blocked on a task",
      held({
        status: "blocked",
        block: { reason: "r", waiting_on: "task", waiting_task_id: "t9" },
      }),
      undefined,
      {
        state: "blocked_on_task",
        primary: "Open the blocking task",
        visible: [],
        more: ["Details…", "Links and parent…", "Force release…", COPY, CANCEL],
      },
    ],
    [
      "blocked on something else",
      held({
        status: "blocked",
        block: { reason: "r", waiting_on: "external", waiting_external: "DNS" },
      }),
      undefined,
      {
        state: "blocked_other",
        primary: "Message this agent",
        visible: ["Force release…"],
        more: ["Details…", "Wake…", COPY, CANCEL],
      },
    ],
    [
      "in PR, ready",
      held({ status: "review" }, { prs: [PR] }),
      mergeStatus(),
      {
        state: "in_pr_ready",
        primary: "Merge…",
        visible: ["Recheck", "Pause auto-merge"],
        more: [
          "Details…",
          "Links and parent…",
          "Message this agent",
          "Force release…",
          COPY,
          CANCEL,
        ],
      },
    ],
    [
      "in PR, CI failing",
      held({ status: "review" }, { prs: [PR] }),
      mergeStatus({
        state: "not_ready",
        prs: mergeStatus().prs.map((p) => ({ ...p, state: "CI is failing" })),
      }),
      {
        state: "in_pr_failing",
        primary: "Open the failing check",
        visible: ["Recheck"],
        more: ["Details…", "Wake…", "Force release…", COPY, CANCEL],
      },
    ],
    [
      "in PR, waiting, paused",
      held({ status: "delivering" }, { prs: [{ ...PR, auto_merge_paused: true }] }),
      mergeStatus({ state: "not_ready", prs: [] }),
      {
        state: "in_pr_waiting",
        primary: "Recheck",
        visible: ["Resume auto-merge"],
        more: [
          "Details…",
          "Links and parent…",
          "Message this agent",
          "Force release…",
          COPY,
          CANCEL,
        ],
      },
    ],
    [
      "review without a PR",
      held({ status: "review" }),
      undefined,
      {
        state: "in_pr_waiting",
        primary: "Message this agent",
        visible: [],
        more: ["Details…", "Links and parent…", "Force release…", COPY, CANCEL],
      },
    ],
    [
      "done",
      detail({ status: "done" }),
      undefined,
      { state: "done", primary: "Ack", visible: [], more: ["Details…", COPY] },
    ],
    [
      "done and acked",
      detail({ status: "done", acked_at: "2027-01-02T10:00:00Z" }),
      undefined,
      { state: "done", primary: null, visible: [], more: ["Details…", COPY] },
    ],
    [
      "cancelled",
      detail({ status: "cancelled" }),
      undefined,
      { state: "cancelled", primary: null, visible: [], more: ["Details…", COPY] },
    ],
  ];
  for (const [name, d, merge, want] of rows)
    it(name, () => {
      expect(card(d, merge)).toEqual(want);
    });

  it("offers Merge again for a stopped run with ready PRs, not for one without", () => {
    const d = held({ status: "review" }, { prs: [PR] });
    expect(card(d, mergeStatus({ state: "stopped", ready: 1 })).primary).toBe("Merge…");
    expect(card(d, mergeStatus({ state: "stopped", ready: 0, prs: [] })).primary).toBe("Recheck");
  });

  it("puts Cancel last, below a divider, in danger text", () => {
    const last = actionsFor("open", detail()).at(-1);
    expect(last).toEqual(
      expect.objectContaining({ label: CANCEL, danger: true, separator: true, more: true })
    );
  });

  it("offers Move to backlog to a Plan this claim, even on a requires_plan task, not to held work", () => {
    const planned = { status: "planning", plan_state: "drafting" } as const;
    expect(card(held({ ...planned, requires_plan: true, plan_only: true })).more).toContain(
      "Move to backlog…"
    );
    expect(card(held({ ...planned, requires_plan: false, plan_only: false })).more).not.toContain(
      "Move to backlog…"
    );
    expect(card(held({ status: "claimed" })).more).not.toContain("Move to backlog…");
  });

  it("offers no message or handoff without a holder", () => {
    const d = detail({ status: "delivering" });
    expect(card(d)).toEqual({
      state: "in_pr_waiting",
      primary: null,
      visible: [],
      more: ["Details…", "Links and parent…", "Force release…", COPY, CANCEL],
    });
  });

  it("swaps a live handoff for Cancel handoff and adds Cancel continuation", () => {
    const d = held(
      { status: "claimed" },
      { handoff: "h1", limit_continue: { wait_id: "w", continue_at: "2027-01-02T12:00:00Z" } }
    );
    expect(card(d).more).toEqual([
      "Details…",
      "Wake…",
      "Links and parent…",
      "Cancel handoff",
      "Cancel continuation",
      COPY,
      CANCEL,
    ]);
  });

  it("names every state in words", () => {
    const states: TaskState[] = [
      "requested",
      "backlog",
      "open",
      "planning",
      "plan_waiting",
      "spec_change",
      "working",
      "blocked_on_you",
      "blocked_on_task",
      "blocked_other",
      "in_pr_ready",
      "in_pr_failing",
      "in_pr_waiting",
      "done",
      "cancelled",
    ];
    for (const s of states) expect(stateWords(s).label).not.toBe("");
  });
});
