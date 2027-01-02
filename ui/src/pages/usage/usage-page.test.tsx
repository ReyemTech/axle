import { screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, it, vi } from "vitest";
import { api } from "@/api/client";
import { json, renderApp, shellData } from "@/test/render";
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

/** Every row's `unpriced` out of its 2 requests (0: priced, 1: partly, 2: none). */
function serve(failing = false, unpriced = 0) {
  return vi.spyOn(api, "GET").mockImplementation(((
    path: string,
    init: { params?: { query?: { group?: string } } }
  ) => {
    const query = init.params?.query;
    const shell = shellData(path);
    if (shell) return Promise.resolve(shell);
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
    const shown = rows.map((r) =>
      unpriced === 0
        ? r
        : {
            ...r,
            unpriced,
            cost_micros: unpriced === 2 ? 0 : r.cost_micros,
            estimated_cost_micros: 0,
          }
    );
    return Promise.resolve({
      data: { from: "2026-12-16T00:00:00Z", group: query?.group, rows: shown },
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

  it("writes a fully priced range as dollars", async () => {
    serve();
    renderApp(<UsagePage />);
    const totals = await screen.findByLabelText("Totals");
    expect(await within(totals).findByText("$4.00")).toBeInTheDocument();
    expect(within(totals).queryByText(/not priced|unpriced/i)).toBeNull();
    const byProject = screen.getByRole("table", { name: "Usage by project" });
    expect(await within(byProject).findByText("$3.00")).toBeInTheDocument();
    expect(within(byProject).getByRole("columnheader", { name: "Share of cost" })).toBeVisible();
  });

  it("says a partly priced range is a lower bound", async () => {
    serve(false, 1);
    renderApp(<UsagePage />);
    const totals = await screen.findByLabelText("Totals");
    expect(await within(totals).findByText("≥ $4.00 (some models unpriced)")).toBeInTheDocument();
    expect(within(totals).getByText("2 not priced")).toBeInTheDocument();
    const byProject = screen.getByRole("table", { name: "Usage by project" });
    expect(await within(byProject).findByText("$3.00 + 1 not priced")).toBeInTheDocument();
    expect(
      within(byProject).getByRole("columnheader", { name: "Share of priced cost" })
    ).toBeVisible();
    // The phone's row cards say it too.
    const cards = screen.getByRole("list", { name: "Usage by project" });
    expect(within(cards).getAllByText("$3.00 + 1 not priced")).toHaveLength(1);
  });

  it("never shows $0.00 for a range with no price", async () => {
    serve(false, 2);
    renderApp(<UsagePage />);
    const totals = await screen.findByLabelText("Totals");
    expect(await within(totals).findAllByText("Not priced")).toHaveLength(2);
    expect(screen.queryByText("$0.00")).toBeNull();
    expect(
      screen.getByRole("img", { name: "Tokens per UTC day: 3.0k in all, Not priced" })
    ).toBeInTheDocument();
    const byProject = screen.getByRole("table", { name: "Usage by project" });
    expect((await within(byProject).findAllByText("Not priced")).length).toBeGreaterThan(0);
  });

  it("says so when the server fails", async () => {
    serve(true);
    renderApp(<UsagePage />);
    expect(
      await screen.findByRole("heading", { name: "Usage could not be read" })
    ).toBeInTheDocument();
  });
});
