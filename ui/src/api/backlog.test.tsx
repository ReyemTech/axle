import { act, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { Button } from "@/components/ui/button";
import { json, renderApp } from "@/test/render";
import {
  BULK_MAX,
  batches,
  bulkSummary,
  runBulk,
  useBacklog,
  useBulkPreview,
  usePlanThis,
  useRank,
  type BulkResult,
} from "./backlog";
import { ApiError, api } from "./client";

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

const many = Array.from({ length: 2 * BULK_MAX + 1 }, (_, i) => `t${String(i)}`);

describe("more than the server takes at once", () => {
  it("splits the ids into batches of 50, in order", () => {
    expect(batches(many).map((b) => b.length)).toEqual([50, 50, 1]);
    expect(batches(many).flat()).toEqual(many);
    expect(batches([])).toEqual([]);
  });

  it("runs each batch in turn and answers one combined result", async () => {
    const sent: { ids: string[]; request_id: string }[] = [];
    vi.spyOn(api, "POST").mockImplementation(
      (_: string, init: { body: { ids: string[]; request_id: string } }) => {
        sent.push(init.body);
        return Promise.resolve({
          data: result("start", { started: init.body.ids.length - 1, skipped: 1 }),
          response: json({}),
        });
      }
    );
    const r = await runBulk("start", many);
    expect(sent.map((b) => b.ids.length)).toEqual([50, 50, 1]);
    expect(new Set(sent.map((b) => b.request_id)).size).toBe(3);
    expect(bulkSummary(r)).toBe("98 started, 3 skipped");
  });

  it("says what the earlier batches did when a later one fails", async () => {
    let n = 0;
    vi.spyOn(api, "POST").mockImplementation((() =>
      Promise.resolve(
        n++ === 0
          ? { data: result("start", { started: 50 }), response: json({}) }
          : { error: { error: "boom" }, response: json({}, 409) }
      )) as never);
    const err = await runBulk("start", many).catch((e: unknown) => e);
    expect(err).toBeInstanceOf(ApiError);
    expect((err as ApiError).status).toBe(409);
    expect((err as ApiError).message).toBe("50 started before it stopped: boom");
    // The first batch failing is the server's own error.
    n = 1;
    await expect(runBulk("start", many)).rejects.toThrow("boom");
  });

  it("previews every batch and merges them", async () => {
    const get = vi.spyOn(api, "GET").mockImplementation(((
      _: string,
      init: { params: { query: { ids: string } } }
    ) => {
      const ids = init.params.query.ids.split(",");
      return Promise.resolve({
        data: {
          action: "start",
          tasks: ids.map((id) => ({ id, title: id, eligible: true })),
          eligible: ids.length,
          skipped: 0,
        },
        response: json({}),
      });
    }) as never);
    function Preview() {
      const p = useBulkPreview("start", many, true);
      return <p>{p.data ? `${String(p.data.eligible)} of ${String(p.data.tasks.length)}` : "…"}</p>;
    }
    renderApp(<Preview />);
    expect(await screen.findByText("101 of 101")).toBeInTheDocument();
    expect(get).toHaveBeenCalledTimes(3);
  });
});
