import { render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";
import { ProjectPicker, projectGroups, type Project } from "./project-picker";

const p = (repo: string, lastUsed: string | null = null): Project => ({
  key: `github.com/acme/${repo}`,
  name: repo,
  lastUsed,
});
const names = (projects: Project[]) =>
  projectGroups(projects).map((g) => [g.label, g.items.map((i) => i.label)]);

describe("projectGroups", () => {
  it("lists the five most recent first, then the rest by label, each once", () => {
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
      ["Recent", ["acme › b", "acme › d", "acme › e", "acme › c", "acme › f"]],
      ["Other projects", ["acme › a", "acme › alpha", "acme › zeta"]],
    ]);
  });

  it("has one group without recent use, and no empty rest", () => {
    expect(names([p("b"), p("a")])).toEqual([["All projects", ["acme › a", "acme › b"]]]);
    expect(names([p("a", "2026-12-01")])).toEqual([["Recent", ["acme › a"]]]);
  });

  it("mutes the org, and keeps a project without one whole", () => {
    const [group] = projectGroups([
      { key: "github.com/hivepipe/branding", name: "Brand kit" },
      { key: "scratch", name: "Scratch pad" },
    ]);
    expect(group?.items).toEqual([
      {
        value: "github.com/hivepipe/branding",
        label: "hivepipe › branding",
        lead: "hivepipe › ",
        hint: "Brand kit",
        search: "hivepipe › branding hivepipe/branding Brand kit github.com/hivepipe/branding",
      },
      { value: "scratch", label: "Scratch pad", hint: null, search: "Scratch pad scratch" },
    ]);
  });
});

describe("ProjectPicker", () => {
  const projects: Project[] = [
    { key: "github.com/reyemtech/axle", name: "reyemtech/axle", lastUsed: "2027-01-01" },
    { key: "github.com/reyemtech/site", name: "site" },
    { key: "github.com/hivepipe/site", name: "site" },
    { key: "github.com/hivepipe/branding", name: "Brand kit" },
    { key: "local/macmini/notes", name: "notes" },
  ];

  it("shows the picked project as org › repo and finds a repo under its org", async () => {
    const onChange = vi.fn();
    const user = userEvent.setup();
    render(
      <ProjectPicker projects={projects} value="github.com/reyemtech/axle" onChange={onChange} />
    );
    const input = screen.getByLabelText("Project");
    expect(input).toHaveValue("reyemtech › axle");
    await user.clear(input);
    await user.type(input, "hivepipe/site");
    const option = await screen.findByRole("option", { name: "hivepipe › site" });
    expect(screen.queryByRole("option", { name: "reyemtech › site" })).toBeNull();
    await user.click(option);
    expect(onChange).toHaveBeenLastCalledWith("github.com/hivepipe/site");
  });

  it("matches the display name and a local project's host, the name shown as a hint", async () => {
    const user = userEvent.setup();
    render(<ProjectPicker projects={projects} value={null} onChange={vi.fn()} />);
    const input = screen.getByLabelText("Project");
    await user.type(input, "brand kit");
    expect(
      await screen.findByRole("option", { name: "hivepipe › branding Brand kit" })
    ).toBeInTheDocument();
    await user.clear(input);
    await user.type(input, "macmini");
    expect(await screen.findByRole("option", { name: "macmini › notes" })).toBeInTheDocument();
  });

  it("says when nothing matches", async () => {
    const user = userEvent.setup();
    render(<ProjectPicker projects={projects} value={null} onChange={vi.fn()} label="Move to" />);
    await user.type(screen.getByLabelText("Move to"), "zzz");
    expect(await screen.findByText("No project matches.")).toBeInTheDocument();
  });
});
