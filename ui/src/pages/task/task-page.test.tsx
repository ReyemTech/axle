import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { json, renderApp, shellData } from "@/test/render";
import { api } from "@/api/client";
import { AGENT, PLAN, PR, TASK_ID, detail, held, mergeStatus, planWaiting } from "./fixtures";
import type { MergeStatus, TaskDetail } from "./state";
import { TaskPage, shortId } from "./task-page";

let wide = true;
beforeEach(() => {
  wide = true;
  vi.stubGlobal("matchMedia", (q: string) => ({
    matches: wide,
    media: q,
    addEventListener: () => undefined,
    removeEventListener: () => undefined,
  }));
});
afterEach(() => {
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

function serve(
  d: TaskDetail,
  merge?: MergeStatus | (() => MergeStatus),
  children: TaskDetail["task"][] = []
) {
  const ok = (data: unknown) => Promise.resolve({ data, response: json({}) });
  vi.spyOn(api, "GET").mockImplementation(((path: string) => {
    const shell = shellData(path);
    if (shell) return Promise.resolve(shell);
    if (path === "/v1/operator/projects")
      return ok({
        projects: [
          {
            id: "p1",
            key: "github.com/acme/platform-infra",
            display_name: "platform-infra",
            hidden: false,
          },
        ],
      });
    if (path === "/v1/operator/tasks/{id}") return ok(d);
    if (path.endsWith("/events"))
      return ok({
        events: [{ id: "e1", kind: "plan_submitted", at: "2027-01-02T09:10:00Z", agent_id: AGENT }],
      });
    if (path.endsWith("/children")) return ok({ tasks: children });
    if (path.endsWith("/merge")) return ok(typeof merge === "function" ? merge() : merge);
    if (path.endsWith("/dispatch-targets"))
      return ok({ agents: [{ agent: AGENT, host: "build-01", harness: "codex" }], fleet: [] });
    return Promise.resolve({ error: { error: "unknown" }, response: json({}, 404) });
  }) as never);
  return vi.spyOn(api, "POST").mockResolvedValue({ data: {}, response: json({}) } as never);
}

const post = (spy: ReturnType<typeof serve>, path: string) =>
  (spy.mock.calls as unknown as [string, { body?: unknown }][])
    .filter((c) => c[0] === path)
    .map((c) => c[1].body);

/** The first button of that name (the wide head card's, before the phone's copy). */
const first = async (name: string) => {
  const [button] = await screen.findAllByRole("button", { name });
  if (!button) throw new Error(`no ${name} button`);
  return button;
};

/** Presses Merge 2 PRs and expects one merge write with `body`. */
async function mergesWith(dialog: HTMLElement, spy: ReturnType<typeof serve>, body: object) {
  await userEvent.click(within(dialog).getByRole("button", { name: "Merge 2 PRs" }));
  await waitFor(() => {
    expect(post(spy, "/v1/operator/tasks/{id}/merge")).toEqual([expect.objectContaining(body)]);
  });
}

/** Opens a head action's modal. */
async function openModal(action: string, title: string) {
  await userEvent.click(await first(action));
  return screen.findByRole("dialog", { name: title });
}

describe("TaskPage", () => {
  it("shows the title, the facts in words and only the plan decision's actions", async () => {
    serve(
      held(
        { status: "planning", plan_state: "submitted", requires_plan: true, priority: "high" },
        { plan: PLAN }
      )
    );
    renderApp(<TaskPage id={TASK_ID} />);
    expect(
      await screen.findByRole("heading", { level: 1, name: "Move session storage" })
    ).toBeInTheDocument();
    expect(screen.getAllByText("plan awaiting you").length).toBeGreaterThan(0);
    expect(await screen.findByText("acme › platform-infra")).toBeInTheDocument();
    expect(screen.getByText("build-01/codex", { selector: "span" })).toBeInTheDocument();
    expect(screen.getByText("paused while the plan waits")).toBeInTheDocument();
    expect(screen.getAllByRole("button", { name: "Approve plan…" }).length).toBeGreaterThan(0);
    expect(screen.queryByRole("button", { name: "Dispatch…" })).toBeNull();
    // The plan is rendered markdown, and read-only: no button inside it.
    const plan = screen.getByRole("region", { name: "Plan awaiting your decision" });
    expect(within(plan).getByText("replica").tagName).toBe("STRONG");
    expect(within(plan).queryByRole("button")).toBeNull();
    expect(await screen.findByText(/plan submitted/)).toBeInTheDocument();
  });

  it("approves the plan it read, from the modal", async () => {
    const spy = serve(planWaiting());
    renderApp(<TaskPage id={TASK_ID} />);
    const dialog = await openModal("Approve plan…", "Approve plan");
    await userEvent.type(within(dialog).getByLabelText("Note to the agent (optional)"), "go");
    await userEvent.click(within(dialog).getByRole("button", { name: "Approve plan" }));
    await waitFor(() => {
      expect(post(spy, "/v1/operator/tasks/{id}/plan/approve")).toEqual([
        { plan: "m1", option: null, note: "go" },
      ]);
    });
    expect(await screen.findByText("Plan approved")).toBeInTheDocument();
  });

  it("requires a note to request changes", async () => {
    const spy = serve(planWaiting());
    renderApp(<TaskPage id={TASK_ID} />);
    const dialog = await openModal("Request changes…", "Request changes");
    const submit = within(dialog).getByRole("button", { name: "Request changes" });
    expect(submit).toBeDisabled();
    await userEvent.type(within(dialog).getByLabelText("What to change"), "split step 2");
    await userEvent.click(submit);
    await waitFor(() => {
      expect(post(spy, "/v1/operator/tasks/{id}/plan/changes")).toEqual([
        { plan: "m1", note: "split step 2" },
      ]);
    });
  });

  it("merges the stack it read, with its checks", async () => {
    const spy = serve(held({ status: "review" }, { prs: [PR] }), mergeStatus());
    renderApp(<TaskPage id={TASK_ID} />);
    const dialog = await openModal("Merge…", "Merge");
    expect(within(dialog).getAllByText(/Tax lines in the checkout API/).length).toBeGreaterThan(0);
    await mergesWith(dialog, spy, { fingerprint: "fp1", approve_high_risk: false });
  });

  it("waits for the high-risk approval before merging", async () => {
    serve(held({ status: "review" }, { prs: [PR] }), mergeStatus({ approval_required: true }));
    renderApp(<TaskPage id={TASK_ID} />);
    const dialog = await openModal("Merge…", "Merge");
    const submit = within(dialog).getByRole("button", { name: "Merge 2 PRs" });
    expect(submit).toBeDisabled();
    await userEvent.click(within(dialog).getByRole("checkbox"));
    expect(submit).toBeEnabled();
  });

  it("drops the approval when the stack changes under the open modal", async () => {
    let now = mergeStatus({ approval_required: true });
    const spy = serve(held({ status: "review" }, { prs: [PR] }), () => now);
    const { client } = renderApp(<TaskPage id={TASK_ID} />);
    const dialog = await openModal("Merge…", "Merge");
    await userEvent.click(within(dialog).getByRole("checkbox"));
    const submit = within(dialog).getByRole("button", { name: "Merge 2 PRs" });
    expect(submit).toBeEnabled();
    now = mergeStatus({ approval_required: true, fingerprint: "fp2" });
    await act(() => client.invalidateQueries());
    expect(await within(dialog).findByText(/The stack changed/)).toBeInTheDocument();
    expect(submit).toBeDisabled();
    await userEvent.click(within(dialog).getByRole("button", { name: "Review the new stack" }));
    expect(within(dialog).getByRole("checkbox")).not.toBeChecked();
    await userEvent.click(within(dialog).getByRole("checkbox"));
    await mergesWith(dialog, spy, { fingerprint: "fp2", approve_high_risk: true });
  });

  it("answers the question with one of its choices", async () => {
    const spy = serve(
      held({
        status: "blocked",
        ask: "Which token?",
        options: ["scoped", "wait"],
        question_revision: 4,
        block: { reason: "403", waiting_on: "human" },
      })
    );
    renderApp(<TaskPage id={TASK_ID} />);
    expect(await screen.findByRole("region", { name: "Question for you" })).toBeInTheDocument();
    const dialog = await openModal("Answer…", "Answer");
    await userEvent.click(within(dialog).getByText("wait"));
    await userEvent.click(within(dialog).getByRole("button", { name: "Answer" }));
    await waitFor(() => {
      expect(post(spy, "/v1/operator/tasks/{id}/answer")).toEqual([
        { revision: 4, answer: "wait", note: null },
      ]);
    });
  });

  it("starts a backlog task at once, with Undo", async () => {
    const spy = serve(detail({ status: "backlog" }));
    renderApp(<TaskPage id={TASK_ID} />);
    await userEvent.click(await first("Start"));
    expect(await screen.findByText("Started")).toBeInTheDocument();
    await userEvent.click(screen.getByRole("button", { name: "Undo" }));
    await waitFor(() => {
      expect(post(spy, "/v1/operator/tasks/{id}/backlog")).toHaveLength(1);
    });
  });

  it("offers no Undo for Start when backlog subtasks start with it", async () => {
    serve(detail({ status: "backlog" }), undefined, [
      { ...detail({ status: "backlog" }).task, id: "child", parent_id: TASK_ID },
    ]);
    renderApp(<TaskPage id={TASK_ID} />);
    await screen.findByRole("heading", { level: 1 });
    await waitFor(() => {
      expect(api.GET).toHaveBeenCalledWith("/v1/operator/tasks/{id}/children", expect.anything());
    });
    await userEvent.click(await first("Start"));
    expect(await screen.findByText("Started")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Undo" })).toBeNull();
  });

  it("dispatches to a live agent it lists", async () => {
    const spy = serve(detail());
    renderApp(<TaskPage id={TASK_ID} />);
    const dialog = await openModal("Dispatch…", "Dispatch");
    await userEvent.click(await within(dialog).findByText("build-01/codex (live)"));
    await userEvent.click(within(dialog).getByRole("button", { name: "Dispatch" }));
    await waitFor(() => {
      expect(post(spy, "/v1/operator/tasks/{id}/dispatch")).toEqual([
        expect.objectContaining({ target: { type: "agent", agent: AGENT } }),
      ]);
    });
  });

  it("cancels only after the confirm dialog", async () => {
    const spy = serve(detail());
    renderApp(<TaskPage id={TASK_ID} />);
    await screen.findByRole("heading", { level: 1 });
    await userEvent.click(await first("More actions"));
    await userEvent.click(await screen.findByRole("menuitem", { name: "Cancel task…" }));
    const alert = await screen.findByRole("alertdialog", { name: "Cancel task" });
    expect(post(spy, "/v1/operator/tasks/{id}/cancel")).toHaveLength(0);
    await userEvent.click(within(alert).getByRole("button", { name: "Cancel task" }));
    await waitFor(() => {
      expect(post(spy, "/v1/operator/tasks/{id}/cancel")).toHaveLength(1);
    });
  });

  it("shows a 409 as changed meanwhile", async () => {
    serve(planWaiting());
    vi.spyOn(api, "POST").mockResolvedValue({
      error: { error: "plan_changed" },
      response: json({}, 409),
    } as never);
    renderApp(<TaskPage id={TASK_ID} />);
    const dialog = await openModal("Approve plan…", "Approve plan");
    await userEvent.click(within(dialog).getByRole("button", { name: "Approve plan" }));
    expect(
      await screen.findByText("Could not approve the plan: it changed meanwhile")
    ).toBeInTheDocument();
  });

  it("puts the panels behind Thread, Plan and Delivery tabs on a phone", async () => {
    wide = false;
    serve(planWaiting());
    renderApp(<TaskPage id={TASK_ID} />);
    const tabs = await screen.findByRole("tablist", { name: "Task panels" });
    expect(
      within(tabs)
        .getAllByRole("tab")
        .map((t) => t.textContent)
    ).toEqual(["Thread", "Plan", "Delivery"]);
    await userEvent.click(within(tabs).getByRole("tab", { name: "Delivery" }));
    expect(await screen.findByText("No pull request yet.")).toBeInTheDocument();
  });

  it("says when the task cannot be read", async () => {
    vi.spyOn(api, "GET").mockImplementation(((path: string) =>
      Promise.resolve(
        shellData(path) ?? { error: { error: "unknown task" }, response: json({}, 404) }
      )) as never);
    renderApp(<TaskPage id={TASK_ID} />);
    expect(await screen.findByText("unknown task")).toBeInTheDocument();
  });

  it("writes the short id as the server does", () => {
    expect(shortId(TASK_ID)).toBe("axl-3f9c2a1e");
  });
});
