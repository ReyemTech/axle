import { act, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { Button } from "@/components/ui/button";
import { json, renderApp } from "@/test/render";
import { bulkSummary, useBacklog, usePlanThis, useRank, type BulkResult } from "./backlog";
import { api } from "./client";

afterEach(() => {
  vi.restoreAllMocks();
});

const result = (action: string, summary: Partial<BulkResult["summary"]>): BulkResult => ({
  request_id: "r",
  action,
  outcomes: [],
  summary: { started: 0, plan_requested: 0, skipped: 0, failed: 0, ...summary },
});

describe("bulkSummary", () => {
  it("gives the action's count and only the other counts that are not zero", () => {
    expect(bulkSummary(result("start", { started: 3 }))).toBe("3 started");
    expect(bulkSummary(result("plan", { plan_requested: 1, skipped: 2, failed: 1 }))).toBe(
      "1 plan requested, 2 skipped, 1 failed"
    );
    expect(bulkSummary(result("plan", { plan_requested: 2 }))).toBe("2 plans requested");
  });
});

function Probe({ project }: { project: string | null }) {
  const b = useBacklog(project);
  const plan = usePlanThis();
  const rank = useRank();
  return (
    <>
      <p>{b.data ? `${String(b.data.sections.length)} sections` : "loading"}</p>
      <Button onClick={() => plan.mutate("t1")}>plan</Button>
      <Button onClick={() => rank.mutate({ id: "t1", clear: true })}>clear</Button>
    </>
  );
}

describe("backlog hooks", () => {
  it("reads the scope's backlog, plans a task and clears a rank", async () => {
    const get = vi
      .spyOn(api, "GET")
      .mockResolvedValue({ data: { sections: [] }, response: json({}) } as never);
    const post = vi.spyOn(api, "POST").mockResolvedValue({ data: {}, response: json({}) } as never);
    renderApp(<Probe project="p1" />);
    expect(await screen.findByText("0 sections")).toBeInTheDocument();
    expect(get).toHaveBeenCalledWith(
      "/v1/operator/backlog",
      expect.objectContaining({ params: { query: { project: "p1" } } })
    );
    await act(async () => {
      screen.getByRole("button", { name: "plan" }).click();
      await Promise.resolve();
    });
    expect(await screen.findByText("Plan requested")).toBeInTheDocument();
    await act(async () => {
      screen.getByRole("button", { name: "clear" }).click();
      await Promise.resolve();
    });
    expect(post).toHaveBeenCalledWith(
      "/v1/operator/tasks/{id}/rank",
      expect.objectContaining({
        params: { path: { id: "t1" } },
        body: { after: null, before: null, clear: true, project: null },
      })
    );
  });
});
