import { render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";
import { ProjectPicker, projectGroups, type Project } from "./project-picker";

const p = (name: string, lastUsed: string | null = null): Project => ({
  key: `k/${name}`,
  name,
  lastUsed,
});
const names = (projects: Project[]) =>
  projectGroups(projects).map((g) => [g.label, g.items.map((i) => i.label)]);

describe("projectGroups", () => {
  it("lists the five most recent first, then the rest by name, each once", () => {
    const projects = [
      p("zeta"),
      p("a", "2026-12-01"),
      p("b", "2026-12-06"),
      p("c", "2026-12-03"),
      p("d", "2026-12-05"),
      p("e", "2026-12-04"),
      p("f", "2026-12-02"),
      p("alpha"),
    ];
    expect(names(projects)).toEqual([
      ["Recent", ["b", "d", "e", "c", "f"]],
      ["Other projects", ["a", "alpha", "zeta"]],
    ]);
  });

  it("has one group without recent use, and no empty rest", () => {
    expect(names([p("b"), p("a")])).toEqual([["All projects", ["a", "b"]]]);
    expect(names([p("a", "2026-12-01")])).toEqual([["Recent", ["a"]]]);
  });
});

describe("ProjectPicker", () => {
  it("filters by typing and picks a project", async () => {
    const onChange = vi.fn();
    const user = userEvent.setup();
    render(
      <ProjectPicker
        projects={[p("axle", "2027-01-01"), p("iac"), p("site")]}
        value="k/axle"
        onChange={onChange}
      />
    );
    const input = screen.getByLabelText("Project");
    expect(input).toHaveValue("axle");
    await user.clear(input);
    await user.type(input, "ia");
    await user.click(await screen.findByRole("option", { name: "iac" }));
    expect(onChange).toHaveBeenLastCalledWith("k/iac");
  });

  it("says when nothing matches", async () => {
    const user = userEvent.setup();
    render(
      <ProjectPicker projects={[p("axle")]} value={null} onChange={vi.fn()} label="Move to" />
    );
    await user.type(screen.getByLabelText("Move to"), "zzz");
    expect(await screen.findByText("No project matches.")).toBeInTheDocument();
  });
});
