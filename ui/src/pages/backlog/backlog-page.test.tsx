import { screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, it, vi } from "vitest";
import { api } from "@/api/client";
import { json, oneProject, renderApp, shellData } from "@/test/render";
import { row } from "./backlog-fixtures";
import { BacklogPage } from "./backlog-page";

const sections = [
  {
    project_id: "p1",
    active: [
      row(
        "s",
        { rankable: false, plan: "Plan waiting for you", plan_only: true, starts: 0 },
        { status: "planning" }
      ),
    ],
    rows: [
      row("a", { down: { after: "b", before: null } }, { title: "Alpha" }),
      row(
        "b",
        { up: { after: null, before: "a" }, starts: 3, epic: { started: 0, total: 2 } },
        { title: "Bravo", priority: "high" }
      ),
    ],
  },
];

function serve({ failing = false, empty = false } = {}) {
  const get = vi.spyOn(api, "GET").mockImplementation(((path: string) => {
    const shell = shellData(path);
    if (shell) return Promise.resolve(shell);
    if (path === "/v1/operator/projects") return Promise.resolve(oneProject);
    if (path === "/v1/operator/backlog/bulk")
      return Promise.resolve({
        data: {
          action: "start",
          eligible: 1,
          skipped: 1,
          tasks: [
            { id: "a", title: "Alpha", eligible: true, starts: 1, gated: 0, plan_first: false },
            { id: "b", title: "Bravo", eligible: false, reason: "plan_approved" },
          ],
        },
        response: json({}),
      });
    if (failing) return Promise.resolve({ error: { error: "boom" }, response: json({}, 404) });
    return Promise.resolve({
      data: { sections: empty ? [] : sections },
      response: json({}),
    });
  }) as never);
  const post = vi.spyOn(api, "POST").mockImplementation((path: string) =>
    Promise.resolve({
      data:
        path === "/v1/operator/backlog/bulk"
          ? {
              request_id: "r",
              action: "start",
              outcomes: [],
              summary: { started: 1, plan_requested: 0, skipped: 1, failed: 0 },
            }
          : row("a").task,
      response: json({}),
    })
  );
  return { get, post };
}

afterEach(() => {
  vi.restoreAllMocks();
});

const table = () => screen.getByRole("table", { name: "Parked tasks" });
/** The page with its data read, and `name`'s row ticked. */
async function ticked(name: string, mocks: object = serve()) {
  const u = userEvent.setup();
  renderApp(<BacklogPage />);
  await screen.findByRole("table", { name: "Parked tasks" });
  await u.click(within(table()).getByRole("checkbox", { name }));
  return { ...(mocks as ReturnType<typeof serve>), u };
}
const startedOne = (post: ReturnType<typeof serve>["post"], id: string) =>
  waitFor(() =>
    expect(post).toHaveBeenCalledWith(
      "/v1/operator/tasks/{id}/start",
      expect.objectContaining({ params: { path: { id } } })
    )
  );
const headButton = async (name: string) => {
  const [b] = await screen.findAllByRole("button", { name });
  if (!b) throw new Error(`no ${name}`);
  return b;
};

describe("BacklogPage", () => {
  it("lists parked work in order with its facts, and the active work apart", async () => {
    serve();
    renderApp(<BacklogPage />);
    await screen.findByRole("table", { name: "Parked tasks" });
    expect(within(table()).getByText(/High priority · Epic · 0 of 2 started/)).toBeInTheDocument();
    expect(within(table()).getAllByText("acme › api")).toHaveLength(2);
    const active = screen.getByRole("table", { name: "Started or being planned" });
    expect(within(active).getByText("Plan waiting for you")).toBeInTheDocument();
    // An active row has nothing to tick.
    expect(within(active).queryByRole("checkbox")).toBeNull();
  });

  it("sorts by a column and filters by words", async () => {
    serve();
    const u = userEvent.setup();
    renderApp(<BacklogPage />);
    await screen.findByRole("table", { name: "Parked tasks" });
    await u.click(within(table()).getByRole("button", { name: /^Priority/ }));
    const first = () => within(table()).getAllByRole("row")[1];
    expect(first()).toHaveTextContent("Bravo");
    await u.click(within(table()).getByRole("button", { name: /^Priority/ }));
    expect(first()).toHaveTextContent("Alpha");
    await u.type(screen.getByRole("searchbox", { name: "Filter" }), "brav");
    expect(within(table()).queryByText("Alpha")).toBeNull();
    await u.clear(screen.getByRole("searchbox", { name: "Filter" }));
    await u.type(screen.getByRole("searchbox", { name: "Filter" }), "zzz");
    expect(screen.getByText("No row matches “zzz”.")).toBeInTheDocument();
  });

  it("offers one ticked task its own actions and starts it at once", async () => {
    const { post, u } = await ticked("Select: Alpha");
    expect(screen.getByText("1 task selected.")).toBeInTheDocument();
    await u.click(await headButton("Move down"));
    expect(post).toHaveBeenCalledWith(
      "/v1/operator/tasks/{id}/rank",
      expect.objectContaining({ body: { after: "b", before: null, clear: false, project: null } })
    );
    await u.click(await headButton("Start"));
    await startedOne(post, "a");
    expect(await screen.findByText("Task started")).toBeInTheDocument();
  });

  it("asks before a Start that moves an epic's subtasks", async () => {
    const { post, u } = await ticked("Select: Bravo");
    await u.click(await headButton("Start 3 tasks…"));
    const dialog = await screen.findByRole("alertdialog", { name: "Start 3 tasks?" });
    await u.click(within(dialog).getByRole("button", { name: "Start 3 tasks" }));
    await startedOne(post, "b");
  });

  it("previews a bulk Start, then runs it and says what happened", async () => {
    const { post, u } = await ticked("Select all shown");
    expect(screen.getByText("2 tasks selected.")).toBeInTheDocument();
    // The phone's bar says it too.
    expect(screen.getByRole("region", { name: "Selected tasks" })).toHaveTextContent("2 selected");
    await u.click(await headButton("Start 2 tasks…"));
    const dialog = await screen.findByRole("alertdialog", { name: "Start 1 task?" });
    expect(within(dialog).getByText("Plan already approved")).toBeInTheDocument();
    await u.click(within(dialog).getByRole("button", { name: "Start 1 task" }));
    await waitFor(() =>
      expect(post).toHaveBeenCalledWith(
        "/v1/operator/backlog/bulk",
        expect.objectContaining({
          body: expect.objectContaining({ action: "start", ids: ["a", "b"] }) as object,
        })
      )
    );
    expect(await screen.findByText("1 started, 1 skipped")).toBeInTheDocument();
    await waitFor(() => expect(screen.queryByText("2 tasks selected.")).toBeNull());
  });

  it("holds the same actions in the phone's bar at the bottom", async () => {
    const { u } = await ticked("Select: Alpha");
    const bar = screen.getByRole("region", { name: "Selected tasks" });
    const [start] = within(bar).getAllByRole("button", { name: "Start" });
    if (!start) throw new Error("no Start in the bar");
    await u.click(start);
    expect(await screen.findByText("Task started")).toBeInTheDocument();
  });

  it("says so when empty or failing", async () => {
    serve({ empty: true });
    const { unmount } = renderApp(<BacklogPage />);
    expect(
      await screen.findByRole("heading", { name: "Nothing in the backlog" })
    ).toBeInTheDocument();
    unmount();
    serve({ failing: true });
    renderApp(<BacklogPage />);
    expect(
      await screen.findByRole("heading", { name: "The backlog could not be read" })
    ).toBeInTheDocument();
  });

  it("sends more than 50 selected tasks in batches", async () => {
    const rows = Array.from({ length: 51 }, (_, i) =>
      row(`n${String(i)}`, {}, { title: `Many ${String(i)}` })
    );
    let previews = 0;
    const sent: number[] = [];
    vi.spyOn(api, "GET").mockImplementation(((
      path: string,
      init: { params?: { query?: { ids?: string } } }
    ) => {
      const shell = shellData(path);
      if (shell) return Promise.resolve(shell);
      if (path === "/v1/operator/projects") return Promise.resolve(oneProject);
      if (path === "/v1/operator/backlog/bulk") {
        previews += 1;
        const ids = (init.params?.query?.ids ?? "").split(",");
        return Promise.resolve({
          data: {
            action: "start",
            eligible: ids.length,
            skipped: 0,
            tasks: ids.map((id) => ({ id, title: id, eligible: true, starts: 1 })),
          },
          response: json({}),
        });
      }
      return Promise.resolve({
        data: { sections: [{ project_id: "p1", active: [], rows }] },
        response: json({}),
      });
    }) as never);
    vi.spyOn(api, "POST").mockImplementation((_: string, init: { body: { ids: string[] } }) => {
      sent.push(init.body.ids.length);
      return Promise.resolve({
        data: {
          request_id: "r",
          action: "start",
          outcomes: [],
          summary: { started: init.body.ids.length, plan_requested: 0, skipped: 0, failed: 0 },
        },
        response: json({}),
      });
    });
    const { u } = await ticked("Select all shown", {});
    await u.click(await headButton("Start 51 tasks…"));
    const dialog = await screen.findByRole("alertdialog", { name: "Start 51 tasks?" });
    expect(dialog).toHaveTextContent("runs in 2 batches");
    expect(previews).toBe(2);
    await u.click(within(dialog).getByRole("button", { name: "Start 51 tasks" }));
    expect(await screen.findByText("51 started")).toBeInTheDocument();
    expect(sent).toEqual([50, 1]);
  });
});
