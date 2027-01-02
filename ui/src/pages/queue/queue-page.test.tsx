import { screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, it, vi } from "vitest";
import { api } from "@/api/client";
import { task } from "@/test/board-data";
import { json, renderApp, withProjects } from "@/test/render";
import { QueuePage } from "./queue-page";

const item = (id: string, ranked = false) => ({
  task: { ...task(id), priority: "high" },
  ranked,
  reason: ranked ? "ranked by you" : "oldest first",
  unblocks: 0,
});

function serve(groups: unknown[], rank: { status?: number } = {}) {
  vi.spyOn(api, "GET").mockImplementation(((path: string) => {
    const shell = withProjects(path);
    if (shell) return Promise.resolve(shell);
    return Promise.resolve({ data: { groups }, response: json({}) });
  }) as unknown as typeof api.GET);
  return vi.spyOn(api, "POST").mockImplementation(((_: string, init: { body: { task: string } }) =>
    Promise.resolve(
      rank.status
        ? { error: { error: "queue_changed" }, response: json({}, rank.status) }
        : {
            data: { task: { ...task(init.body.task), priority: "high" }, position: 2, of: 3 },
            response: json({}),
          }
    )) as unknown as typeof api.POST);
}

afterEach(() => vi.restoreAllMocks());

describe("QueuePage", () => {
  it("lists each priority in pick order with only the valid moves", async () => {
    serve([
      { priority: "urgent", items: [] },
      { priority: "high", items: [item("a"), item("b"), item("c", true)] },
    ]);
    renderApp(<QueuePage />);
    const list = await screen.findByRole("list", { name: "High priority" });
    expect(screen.getByRole("heading", { name: "High priority · 3 tasks" })).toBeInTheDocument();
    expect(screen.queryByRole("list", { name: "Urgent priority" })).toBeNull();
    const rows = within(list).getAllByRole("listitem");
    const at = (i: number) => within(rows[i] ?? list);
    expect(at(0).queryByRole("button", { name: /Move up/ })).toBeNull();
    expect(at(0).queryByRole("button", { name: /Move to top/ })).toBeNull();
    expect(at(2).queryByRole("button", { name: /Move down/ })).toBeNull();
    expect(at(2).getByRole("button", { name: /Clear rank/ })).toBeInTheDocument();
    expect(at(0).getByText(/acme › api · oldest first/)).toBeInTheDocument();
  });

  it("moves a task down from the keyboard and says where it went", async () => {
    const post = serve([{ priority: "high", items: [item("a"), item("b"), item("c")] }]);
    renderApp(<QueuePage />);
    const down = await screen.findByRole("button", { name: "Move down: Task a" });
    down.focus();
    await userEvent.keyboard("{Enter}");
    expect(post).toHaveBeenCalledWith("/v1/operator/queue/rank", {
      body: { after: null, before: null, clear: false, project: null, task: "a", position: "down" },
    });
    expect(await screen.findByText('"Task a" is now 2 of 3 in high priority')).toBeInTheDocument();
  });

  it("says when the Queue changed meanwhile", async () => {
    serve([{ priority: "high", items: [item("a"), item("b")] }], { status: 409 });
    renderApp(<QueuePage />);
    await userEvent.click(await screen.findByRole("button", { name: "Move to top: Task b" }));
    expect(
      await screen.findByText("Could not move the task: it changed meanwhile")
    ).toBeInTheDocument();
  });

  it("says when there is nothing open", async () => {
    serve([]);
    renderApp(<QueuePage />);
    expect(await screen.findByText("No open tasks.")).toBeInTheDocument();
  });
});
