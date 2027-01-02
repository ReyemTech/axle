import { screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, it, vi } from "vitest";
import { api } from "@/api/client";
import { json, renderApp } from "@/test/render";
import { UsagePage } from "./usage-page";

const row = (key: string | null, cost: number, extra: object = {}) => ({
  key,
  requests: 2,
  sessions: 1,
  input: 1000,
  output: 500,
  cache_write: 0,
  cache_read: 0,
  cost_micros: cost,
  unpriced: 0,
  estimated_cost_micros: 0,
  ...extra,
});

function serve(failing = false) {
  return vi.spyOn(api, "GET").mockImplementation(((
    path: string,
    init: { params?: { query?: { group?: string } } }
  ) => {
    const query = init.params?.query;
    if (failing) return Promise.resolve({ error: { error: "boom" }, response: json({}, 404) });
    if (path === "/v1/operator/projects")
      return Promise.resolve({
        data: {
          projects: [{ id: "p1", key: "github.com/acme/api", display_name: "api", hidden: false }],
        },
        response: json({}),
      });
    const rows =
      query?.group === "day"
        ? [
            row("2026-12-21", 1_000_000),
            row("2026-12-22", 3_000_000, { estimated_cost_micros: 500_000 }),
          ]
        : query?.group === "project"
          ? [row("p1", 3_000_000), row(null, 1_000_000)]
          : [row("claude-opus-4", 4_000_000)];
    return Promise.resolve({
      data: { from: "2026-12-16T00:00:00Z", group: query?.group, rows },
      response: json({}),
    });
  }) as never);
}

afterEach(() => {
  vi.restoreAllMocks();
  window.history.replaceState(null, "", "/");
});

describe("UsagePage", () => {
  it("sums the range, charts each day and breaks it down by project", async () => {
    const get = serve();
    renderApp(<UsagePage />);
    const totals = await screen.findByLabelText("Totals");
    expect(await within(totals).findByText("$4.00")).toBeInTheDocument();
    expect(within(totals).getByText("$0.50")).toBeInTheDocument();
    expect(
      screen.getByRole("img", { name: "Tokens per UTC day: 3.0k in all, $4.00" })
    ).toBeInTheDocument();
    const byProject = screen.getByRole("table", { name: "Usage by project" });
    expect(await within(byProject).findByText("acme › api")).toBeInTheDocument();
    expect(within(byProject).getByText("no project")).toBeInTheDocument();
    expect(within(byProject).getByText("75%")).toBeInTheDocument();
    const days = screen.getByRole("table", { name: "Usage per day" });
    const first = within(days).getAllByRole("row")[1];
    expect(first).toHaveTextContent("Tue 22 Dec");
    expect(get).toHaveBeenCalledWith(
      "/v1/operator/usage/breakdown",
      expect.objectContaining({ params: { query: { days: 7, group: "day" } } })
    );
  });

  it("keeps the range and grouping in the URL", async () => {
    window.history.replaceState(null, "", "/ui/usage?days=30&group=model");
    const get = serve();
    const u = userEvent.setup();
    renderApp(<UsagePage />);
    expect(await screen.findByRole("table", { name: "Usage by model" })).toBeInTheDocument();
    expect(get).toHaveBeenCalledWith(
      "/v1/operator/usage/breakdown",
      expect.objectContaining({ params: { query: { days: 30, group: "model" } } })
    );
    const [range] = screen.getAllByRole("combobox");
    if (!range) throw new Error("no range select");
    await u.click(range);
    await u.click(await screen.findByRole("option", { name: "Last 90 days" }));
    expect(window.location.search).toBe("?days=90&group=model");
    const [refresh] = screen.getAllByRole("button", { name: "Refresh" });
    if (!refresh) throw new Error("no Refresh");
    await u.click(refresh);
  });

  it("says so when the server fails", async () => {
    serve(true);
    renderApp(<UsagePage />);
    expect(
      await screen.findByRole("heading", { name: "Usage could not be read" })
    ).toBeInTheDocument();
  });
});
