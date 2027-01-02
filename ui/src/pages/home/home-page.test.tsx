import { screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, it, vi } from "vitest";
import { api } from "@/api/client";
import { json, renderApp, shellData } from "@/test/render";
import { HomePage } from "./home-page";

const recently = (min: number) => new Date(Date.now() - min * 60_000).toISOString();
const card = (key: string, decision: boolean, project: string | null = null) => ({
  key,
  fingerprint: key,
  need: decision ? "plan" : "ci-failing",
  label: decision ? "Plan to approve" : "CI failing",
  decision,
  title: `Card ${key}`,
  task_id: `t-${key}`,
  project_key: project,
  since: recently(10),
  options: [],
  stale: false,
});
const agent = (id: string, live: boolean, extra: object = {}) => ({
  id,
  harness: "claude-code",
  host: id,
  project_id: "p1",
  session_id: `s-${id}`,
  account: null,
  live,
  last_seen_at: recently(2),
  last_activity_at: recently(3),
  last_tool: "Bash",
  current_task: null,
  woken_at: null,
  woken_task: null,
  skills: [],
  ...extra,
});

function serve(data: Record<string, unknown> = {}, failing: string | null = null) {
  const defaults: Record<string, unknown> = {
    "/v1/operator/needs": {
      needs: [...Array.from({ length: 6 }, (_, i) => card(`d${i}`, true)), card("x", false)],
    },
    "/v1/operator/agents": {
      agents: [
        agent("mac", true, { current_task: { id: "t9", title: "Rotate the keys" } }),
        agent("mbp", false),
      ],
    },
    "/v1/operator/recent": {
      since: recently(120),
      tasks: [
        {
          id: "t7",
          title: "Ship the fix",
          project_id: "p1",
          done_at: recently(5),
          owner: "codex@mbp",
          pr: "PR #12 merged",
          pr_url: "https://github.com/acme/api/pull/12",
        },
      ],
    },
    "/v1/operator/projects": {
      projects: [{ id: "p1", key: "github.com/acme/api", display_name: "api", hidden: false }],
    },
    ...data,
  };
  return vi.spyOn(api, "GET").mockImplementation(((path: string) => {
    if (path === failing)
      return Promise.resolve({ error: { error: "boom" }, response: json({}, 422) });
    if (path in defaults) return Promise.resolve({ data: defaults[path], response: json({}) });
    const shell = shellData(path);
    if (shell) return Promise.resolve(shell);
    return Promise.resolve({ error: { error: "unknown" }, response: json({}, 404) });
  }) as never);
}

afterEach(() => {
  vi.restoreAllMocks();
});

describe("HomePage", () => {
  it("sums up what waits on you, who works on what, and what finished", async () => {
    const u = userEvent.setup();
    serve();
    renderApp(<HomePage />);
    const decisions = await screen.findByRole("list", { name: "Decisions waiting on you" });
    expect(within(decisions).getAllByRole("listitem")).toHaveLength(5);
    expect(screen.getByText("6 decisions wait on you · 1 problem agents are on")).toBeVisible();
    expect(screen.getByText("… 1 more on Needs you.")).toBeVisible();
    expect(screen.getByRole("link", { name: "Open Needs you (7 in all)" })).toHaveAttribute(
      "href",
      "/ui/needs"
    );

    const live = await screen.findByRole("list", { name: "Live agents" });
    expect(within(live).getByText("claude-code@mac")).toBeVisible();
    expect(within(live).getByRole("link", { name: /Rotate the keys/ })).toHaveAttribute(
      "href",
      "/ui/tasks/t9"
    );
    expect(await within(live).findByText("acme › api")).toBeVisible();
    expect(within(live).getByText("last activity 3 min ago · Bash")).toBeVisible();
    await u.click(screen.getByRole("button", { name: "Show 1 stale" }));
    expect(screen.getByRole("list", { name: "Show 1 stale" })).toHaveTextContent("claude-code@mbp");

    const recent = await screen.findByRole("list", { name: "Finished in the last 2 hours" });
    expect(within(recent).getByText("codex@mbp")).toBeVisible();
    expect(within(recent).getByRole("link", { name: "PR #12 merged" })).toHaveAttribute(
      "target",
      "_blank"
    );
    // Something waits on you: Open Needs you is the primary action.
    expect(screen.getAllByRole("button", { name: "Open Needs you" }).length).toBeGreaterThan(0);
    const [refresh] = screen.getAllByRole("button", { name: "Refresh" });
    if (!refresh) throw new Error("no Refresh");
    await u.click(refresh);
  });

  it("says when nothing waits, nobody is live and nothing finished", async () => {
    serve({
      "/v1/operator/needs": { needs: [] },
      "/v1/operator/agents": { agents: [agent("mbp", false)] },
      "/v1/operator/recent": { since: recently(120), tasks: [] },
    });
    renderApp(<HomePage />);
    expect(await screen.findByText("Nothing waits on you.")).toBeVisible();
    expect(await screen.findByText("No agent is live right now.")).toBeVisible();
    expect(await screen.findByText("Nothing finished in the last 2 hours.")).toBeVisible();
  });

  it("offers to connect a machine when no agent was seen", async () => {
    serve({ "/v1/operator/agents": { agents: [] } });
    renderApp(<HomePage />);
    expect(await screen.findByRole("link", { name: "Connect a machine" })).toBeVisible();
  });

  it("says which section could not be read", async () => {
    serve({}, "/v1/operator/agents");
    renderApp(<HomePage />);
    expect(await screen.findByRole("heading", { name: "Agents could not be read" })).toBeVisible();
    expect(screen.queryByRole("list", { name: "Live agents" })).toBeNull();
  });
});
