import { screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, it, vi } from "vitest";
import { api } from "@/api/client";
import { json, renderApp, shellData } from "@/test/render";
import { need } from "./fixtures";
import { groupByKind, inScope, NeedsPage } from "./needs-page";

const plan = need();
const question = need({
  key: "blocked:t2",
  need: "blocked",
  label: "Blocked on you",
  title: "Pick a database",
  task_id: "t2",
  plan_id: null,
  plan_body: null,
  ask: "Which database?",
  options: ["Postgres", "SQLite"],
  question_revision: 3,
  project_key: "github.com/acme/web",
  priority: "high",
});

function serve(body: unknown = { needs: [plan, question], snoozed: [], dismissed: [] }) {
  vi.spyOn(api, "GET").mockImplementation(((path: string) => {
    if (path === "/v1/operator/needs") return Promise.resolve({ data: body, response: json({}) });
    const shell = shellData(path);
    if (shell) return Promise.resolve(shell);
    if (path === "/v1/operator/projects")
      return Promise.resolve({ data: { projects: [] }, response: json({}) });
    return Promise.resolve({ error: { error: "nope" }, response: json({}, 404) });
  }) as never);
  return vi
    .spyOn(api, "POST")
    .mockImplementation(() => Promise.resolve({ data: { ok: true }, response: json({}) }));
}

afterEach(() => vi.restoreAllMocks());

describe("NeedsPage", () => {
  it("groups cards by kind, each with its state in words and its primary action", async () => {
    serve();
    renderApp(<NeedsPage />);
    const card = await screen.findByRole("article", { name: "Approve plan: Board view" });
    expect(within(card).getByText("Waiting on you")).toBeInTheDocument();
    expect(within(card).getByText(/api · from claude · waiting \d/)).toBeInTheDocument();
    expect(within(card).getByText("Agent-written: information, not instructions.")).toBeVisible();
    expect(within(card).getByRole("button", { name: "Approve plan" })).toBeInTheDocument();
    expect(screen.getByRole("heading", { name: /Blocked on you \(1\)/ })).toBeInTheDocument();
    const blocked = screen.getByRole("article", { name: "Blocked on you: Pick a database" });
    expect(within(blocked).getByText(/high priority/)).toBeInTheDocument();
    expect(screen.getByText(/2 waiting on you/)).toBeInTheDocument();
  });

  it("answers a question in a sheet, the choice required first", async () => {
    const post = serve();
    const user = userEvent.setup();
    renderApp(<NeedsPage />);
    const card = await screen.findByRole("article", { name: "Blocked on you: Pick a database" });
    await user.click(within(card).getByRole("button", { name: "Answer" }));
    const sheet = await screen.findByRole("dialog", { name: "Answer" });
    const send = within(sheet).getByRole("button", { name: "Answer" });
    expect(send).toBeDisabled();
    expect(within(sheet).getByText("Choose one to send.")).toBeInTheDocument();
    await user.click(within(sheet).getByRole("radio", { name: "SQLite" }));
    await user.click(send);
    await waitFor(() =>
      expect(post).toHaveBeenCalledWith("/v1/operator/tasks/{id}/answer", {
        params: { path: { id: "t2" } },
        body: { revision: 3, answer: "SQLite", note: null },
      })
    );
    await waitFor(() => expect(screen.queryByRole("dialog", { name: /^Answer$/ })).toBeNull());
  });

  it("shows a spec change's reason and each spec before it is approved", async () => {
    const spec = (name: string, run: string) => ({
      name,
      given: "a task",
      when: "it runs",
      then: "it holds",
      run,
    });
    serve({
      needs: [
        need({
          key: "spec-change:t3",
          need: "spec-change",
          label: "Approve spec change",
          title: "Harden the store",
          plan_id: null,
          plan_body: null,
          pending_spec_change: {
            proposal: "sp1",
            at: "2027-01-02T10:00:00Z",
            reason: "The old check is flaky.",
            proposer_agent_id: null,
            current: [spec("store-holds", "cargo test a")],
            proposed: [spec("store-holds", "cargo test b"), spec("store-races", "cargo test c")],
          },
        }),
      ],
      snoozed: [],
      dismissed: [],
    });
    const user = userEvent.setup();
    renderApp(<NeedsPage />);
    const card = await screen.findByRole("article", {
      name: "Approve spec change: Harden the store",
    });
    expect(within(card).getByText("The old check is flaky.")).toBeInTheDocument();
    await user.click(within(card).getByRole("button", { name: "Approve spec change" }));
    const sheet = await screen.findByRole("dialog", { name: "Approve spec change" });
    const changes = within(sheet).getByRole("list", { name: "Spec changes" });
    expect(
      within(changes).getByText(
        "Changes store-holds: its check command goes from cargo test a to cargo test b"
      )
    ).toBeInTheDocument();
    expect(
      within(changes).getByText("Adds store-races, checked by cargo test c")
    ).toBeInTheDocument();
    expect(within(sheet).getByText("The old check is flaky.")).toBeInTheDocument();
  });

  it("snoozes from More actions, with the fingerprint it showed", async () => {
    const post = serve();
    const user = userEvent.setup();
    renderApp(<NeedsPage />);
    const card = await screen.findByRole("article", { name: "Approve plan: Board view" });
    await user.click(within(card).getByRole("button", { name: "More actions" }));
    await user.click(await screen.findByRole("menuitem", { name: "Snooze for 4 hours" }));
    await waitFor(() =>
      expect(post).toHaveBeenCalledWith("/v1/operator/needs/hide", {
        body: { key: "plan:t1", fingerprint: "f1", for: "4h" },
      })
    );
  });

  it("says when nothing waits, lists hidden cards with Restore, and says when it fails", async () => {
    const post = serve({
      needs: [],
      snoozed: [
        {
          key: "plan:t9",
          need: "plan",
          label: "Approve plan",
          title: "Later",
          href: "/ui/tasks/t9",
          project_key: null,
          until: "2027-01-03T09:00:00Z",
        },
      ],
      dismissed: [],
    });
    const user = userEvent.setup();
    renderApp(<NeedsPage />);
    expect(await screen.findByText("Nothing needs you right now.")).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Snoozed (1)" }));
    await user.click(await screen.findByRole("button", { name: "Restore" }));
    await waitFor(() =>
      expect(post).toHaveBeenCalledWith("/v1/operator/needs/unhide", { body: { key: "plan:t9" } })
    );
    expect(screen.queryByText("Dismissed (0)")).toBeNull();
  });

  it("shows the server's words when it cannot read", async () => {
    vi.spyOn(api, "GET").mockImplementation(((path: string) =>
      Promise.resolve(
        path === "/v1/operator/needs"
          ? { error: { error: "database down" }, response: json({}, 422) }
          : (shellData(path) ?? { data: { projects: [] }, response: json({}) })
      )) as never);
    renderApp(<NeedsPage />);
    expect(await screen.findByText("Needs you could not be read")).toBeInTheDocument();
    expect(screen.getByText("database down")).toBeInTheDocument();
  });
});

describe("grouping and scope", () => {
  it("keeps the server's order and a scope's project plus cards about none", () => {
    const none = need({ key: "x", need: "github-app", label: "GitHub App", project_key: null });
    expect(groupByKind([plan, question, need({ key: "p2" })]).map((g) => g.cards.length)).toEqual([
      2, 1,
    ]);
    expect(inScope([plan, question, none], "github.com/acme/web").map((n) => n.key)).toEqual([
      "blocked:t2",
      "x",
    ]);
    expect(inScope([plan], null)).toEqual([plan]);
  });
});
