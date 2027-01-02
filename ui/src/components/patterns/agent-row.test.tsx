import { render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it } from "vitest";
import { AgentRow } from "./agent-row";
import { HiddenRows, RowList } from "./row-list";

const words = { who: "codex@mbp", seen: "seen 1 min ago", details: ["last activity 1 min ago"] };

describe("AgentRow in a RowList", () => {
  it("says presence, agent, account, project, task and details in words", () => {
    render(
      <RowList
        label="Live agents"
        rows={[
          {
            key: "a",
            content: (
              <AgentRow
                live
                words={words}
                account="work"
                project="acme › api"
                task={{ href: "/ui/tasks/t1", title: "Rotate the keys" }}
                chatHref="/ui/chat/a"
              />
            ),
          },
        ]}
      />
    );
    const list = screen.getByRole("list", { name: "Live agents" });
    expect(list).toHaveTextContent("live");
    expect(list).toHaveTextContent("codex@mbp · account work");
    expect(list).toHaveTextContent("acme › api");
    expect(screen.getByRole("link", { name: /Rotate the keys/ })).toHaveAttribute(
      "href",
      "/ui/tasks/t1"
    );
    expect(screen.getByRole("link", { name: "Message this agent" })).toHaveAttribute(
      "href",
      "/ui/chat/a"
    );
    // The row wraps; the task takes a line of its own (no fixed columns to squeeze).
    const row = list.querySelector("li");
    expect(row?.className).toContain("flex-wrap");
    expect(row?.className).not.toContain("grid");
    expect(list.querySelector('[data-part="task"]')?.className).toContain("basis-full");
  });

  it("says stale, no project and no task, and hides stale rows behind a toggle", async () => {
    render(
      <HiddenRows
        label="Show 1 stale"
        rows={[
          {
            key: "b",
            content: (
              <AgentRow live={false} words={{ ...words, details: [] }} chatHref="/ui/chat/b" />
            ),
          },
        ]}
      />
    );
    expect(screen.queryByText("No task")).toBeNull();
    await userEvent.click(screen.getByRole("button", { name: "Show 1 stale" }));
    expect(screen.getByText("stale")).toBeVisible();
    expect(screen.getByText("no project")).toBeVisible();
    expect(screen.getByText("No task")).toBeVisible();
  });

  it("renders nothing for no hidden rows", () => {
    const { container } = render(<HiddenRows label="Show 0 stale" rows={[]} />);
    expect(container).toBeEmptyDOMElement();
  });
});
