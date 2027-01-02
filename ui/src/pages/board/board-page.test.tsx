import { screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, it, vi } from "vitest";
import { api } from "@/api/client";
import { card, column, task } from "@/test/board-data";
import { json, renderApp, withProjects } from "@/test/render";
import { BoardPage } from "./board-page";

const many = Array.from({ length: 7 }, (_, i) => card(`o${i}`));
const board = {
  cap: 5,
  stage_columns: false,
  columns: [
    column("open", many, {
      requested: [card("req")],
      gated: [card("gate", "open", { blocked_by: ["0192aaaa-bbbb-7ccc-8ddd-0000deadbeef"] })],
    }),
    column("claimed", [card("c1", "claimed", { lease: { left: 60, ttl: 1800 }, urgent: true })]),
    column("blocked", []),
    column("delivering", [card("d1", "delivering", { stage: "merged", waiting_for: true })], {
      label: "Shipping",
    }),
    column("done", [card("x1", "done")], { done: { unseen: 1, auto_unseen: 0 } }),
  ],
};

function serve(failing = false) {
  const get = vi.spyOn(api, "GET").mockImplementation(((path: string) => {
    const shell = withProjects(path);
    if (shell) return Promise.resolve(shell);
    if (failing) return Promise.resolve({ error: { error: "boom" }, response: json({}, 404) });
    return Promise.resolve({ data: board, response: json({}) });
  }) as unknown as typeof api.GET);
  const post = vi.spyOn(api, "POST").mockImplementation(() =>
    Promise.resolve({
      data: task("o0", "backlog"),
      response: json({}),
    })
  );
  return { get, post };
}

function phone(matches: boolean) {
  vi.stubGlobal("matchMedia", (q: string) => ({
    matches,
    media: q,
    addEventListener: () => undefined,
    removeEventListener: () => undefined,
  }));
}

afterEach(() => {
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
  window.history.replaceState(null, "", "/ui/board");
});

describe("BoardPage", () => {
  it("shows the columns, capped, with their lanes and chips in words", async () => {
    serve();
    renderApp(<BoardPage />);
    const open = await screen.findByRole("region", { name: /Open/ });
    expect(within(open).getByText("9 cards")).toBeInTheDocument();
    expect(within(open).getAllByRole("article")).toHaveLength(7);
    await userEvent.click(within(open).getByRole("button", { name: "Show 2 more" }));
    expect(within(open).getAllByRole("article")).toHaveLength(9);
    expect(within(open).getByText("Requested")).toBeInTheDocument();
    expect(within(open).getByText("blocked by axl-deadbeef")).toBeInTheDocument();
    expect(within(open).getAllByText("acme › api")[0]).toBeInTheDocument();
    // A work request offers no move.
    const req = within(open).getByRole("article", { name: "Task req" });
    expect(within(req).queryByRole("button")).toBeNull();
    expect(screen.getByText("urgent mail")).toBeInTheDocument();
    expect(screen.getByText("lease 1m left")).toBeInTheDocument();
    expect(screen.getByText("waiting for merged")).toBeInTheDocument();
    expect(screen.getByText("Nothing blocked.")).toBeInTheDocument();
    expect(screen.getByText("1 unseen")).toBeInTheDocument();
    const done = screen.getByRole("article", { name: "Task x1" });
    expect(within(done).queryByRole("button")).toBeNull();
  });

  it("moves a card through the Move sheet, offering only its valid moves", async () => {
    const { post } = serve();
    renderApp(<BoardPage />);
    await userEvent.click(await screen.findByRole("button", { name: "Move to…: Task c1" }));
    const sheet = await screen.findByRole("dialog", { name: 'Move "Task c1"' });
    expect(within(sheet).getByRole("button", { name: "Move to Open" })).toBeInTheDocument();
    expect(within(sheet).queryByRole("button", { name: "Move to Backlog" })).toBeNull();
    await userEvent.click(within(sheet).getByRole("button", { name: "Move to Done" }));
    expect(post).toHaveBeenCalledWith("/v1/operator/tasks/{id}/mark-done", {
      params: { path: { id: "c1" } },
      body: { note: null },
    });
    expect(await screen.findByText('Moved "Task o0": now backlog')).toBeInTheDocument();

    await userEvent.click(screen.getByRole("button", { name: "Move to…: Task o0" }));
    await userEvent.click(await screen.findByRole("button", { name: "Move to Backlog" }));
    expect(post).toHaveBeenLastCalledWith("/v1/operator/tasks/{id}/backlog", {
      params: { path: { id: "o0" } },
      body: {},
    });
  });

  it("keeps the priority filter in the query string", async () => {
    const { get } = serve();
    renderApp(<BoardPage />);
    await userEvent.click(await screen.findByRole("combobox", { name: "Priority" }));
    await userEvent.click(await screen.findByRole("option", { name: "High" }));
    expect(window.location.search).toBe("?priority=high");
    expect(get).toHaveBeenCalledWith("/v1/operator/board", {
      params: { query: { priority: "high" } },
      signal: expect.anything() as AbortSignal,
    });
    await userEvent.click(screen.getByRole("combobox", { name: "Priority" }));
    await userEvent.click(await screen.findByRole("option", { name: "Any priority" }));
    expect(window.location.search).toBe("");
  });

  it("says when the board cannot be read", async () => {
    serve(true);
    renderApp(<BoardPage />);
    expect(await screen.findByText("The board could not be read")).toBeInTheDocument();
  });

  it("is a list grouped by status on a phone, Done closed", async () => {
    phone(true);
    serve();
    renderApp(<BoardPage />);
    const blocked = await screen.findByRole("button", { name: "Blocked · 0 cards" });
    expect(blocked).toHaveAttribute("aria-expanded", "false");
    expect(screen.getByRole("button", { name: "Open · 9 cards" })).toHaveAttribute(
      "aria-expanded",
      "true"
    );
    expect(screen.getByRole("button", { name: "Done · 1 unseen" })).toHaveAttribute(
      "aria-expanded",
      "false"
    );
  });

  it("is one column at a time with ?phone=columns", async () => {
    phone(true);
    window.history.replaceState(null, "", "/ui/board?phone=columns");
    serve();
    renderApp(<BoardPage />);
    const tabs = await screen.findByRole("tablist", { name: "Board columns" });
    expect(within(tabs).getByRole("tab", { name: "Open 9" })).toHaveAttribute(
      "aria-selected",
      "true"
    );
    await userEvent.click(within(tabs).getByRole("tab", { name: "Claimed 1" }));
    expect(within(tabs).getByRole("tab", { name: "Claimed 1" })).toHaveAttribute(
      "aria-selected",
      "true"
    );
    expect(screen.getByRole("region", { name: "Open, 9 cards" })).toHaveAttribute("inert");
    expect(screen.getByRole("region", { name: "Claimed, 1 card" })).not.toHaveAttribute("inert");
  });
});
