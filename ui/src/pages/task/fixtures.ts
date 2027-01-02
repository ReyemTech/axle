// Task details for the tests: a base task, changed per state.
import type { MergeStatus, TaskDetail } from "./state";

export const TASK_ID = "01900000-0000-7000-8000-00003f9c2a1e";
export const AGENT = "01900000-0000-7000-8000-0000000000a1";

type Task = TaskDetail["task"];

export function detail(task: Partial<Task> = {}, rest: Partial<TaskDetail> = {}): TaskDetail {
  return {
    task: {
      id: TASK_ID,
      project_id: "p1",
      title: "Move session storage",
      body: "",
      status: "open",
      plan_state: "none",
      requires_plan: false,
      plan_only: false,
      priority: "normal",
      version: 3,
      created_at: "2027-01-02T09:00:00Z",
      updated_at: "2027-01-02T09:00:00Z",
      options: [],
      size: "M",
      requirements: [],
      ...task,
    },
    plan_specs: [],
    agents: [{ id: AGENT, host: "build-01", harness: "codex" }],
    events: [],
    thread: [],
    projects: [],
    related: [],
    prs: [],
    ...rest,
  };
}

export const held = (task: Partial<Task> = {}, rest: Partial<TaskDetail> = {}) =>
  detail({ owner_agent_id: AGENT, owner_session_id: "s1", ...task }, rest);

export const PLAN = {
  id: "m1",
  body: "1. Add a **replica**\n2. Switch writes",
  created_at: "2027-01-02T09:10:00Z",
  importance: "normal",
  kind: "plan",
  options: [],
  to: "human",
  from_agent_id: AGENT,
};

export const PR = {
  number: 412,
  repo: "acme/web-app",
  state: "open",
  url: "https://github.com/acme/web-app/pull/412",
  auto_merge_paused: false,
};

export function mergeStatus(rest: Partial<MergeStatus> = {}): MergeStatus {
  const pr = (n: number, title: string) => ({
    number: n,
    title,
    repo: "acme/web-app",
    url: `https://github.com/acme/web-app/pull/${n}`,
    head_sha: "abc",
    high_paths: [],
    in_run: true,
    ready: true,
    risk: "low",
    state: "ready",
    task_id: TASK_ID,
  });
  return {
    state: "ready",
    task_id: TASK_ID,
    fingerprint: "fp1",
    ready: 2,
    total: 2,
    risk: "low",
    approval_required: false,
    button: "Merge 2 PRs",
    reasons: [],
    prs: [pr(411, "Tax lines in the checkout API"), pr(412, "Render tax per line item")],
    ...rest,
  };
}

/** A plan waiting on you. */
export const planWaiting = () =>
  held({ status: "planning", plan_state: "submitted", requires_plan: true }, { plan: PLAN });
