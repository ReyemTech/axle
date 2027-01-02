import { render, screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import { EmptyState } from "./empty-state";
import { PageHead } from "./page-head";

describe("PageHead", () => {
  it("is the page's one heading, with its meta and actions", () => {
    render(<PageHead title="Backlog" meta="12 tasks" actions={<a href="/x">New task</a>} />);
    expect(screen.getByRole("heading", { level: 1, name: "Backlog" })).toBeInTheDocument();
    expect(screen.getByText("12 tasks")).toBeInTheDocument();
    expect(screen.getByRole("link", { name: "New task" })).toBeInTheDocument();
  });

  it("leaves out what it was not given", () => {
    const { container } = render(<PageHead title="Usage" />);
    expect(container.querySelectorAll("p")).toHaveLength(0);
  });
});

describe("EmptyState", () => {
  it("says what would be here and offers the action", () => {
    render(
      <EmptyState
        title="No tasks yet"
        body="Create one."
        action={<a href="/new">Create a task</a>}
      />
    );
    expect(screen.getByRole("heading", { name: "No tasks yet" })).toBeInTheDocument();
    expect(screen.getByText("Create one.")).toBeInTheDocument();
    expect(screen.getByRole("link", { name: "Create a task" })).toBeInTheDocument();
  });
});
