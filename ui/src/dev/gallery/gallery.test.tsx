import { screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";
import { api } from "@/api/client";
import { App } from "@/App";
import { json, shellData } from "@/test/render";
import { render } from "@testing-library/react";

/** The gallery with no usage from the API. */
function gallery() {
  vi.spyOn(api, "GET").mockImplementation(((path: string) =>
    Promise.resolve(
      shellData(path) ?? { data: { from: "x", by_project: [] }, response: json({}) }
    )) as never);
  const u = userEvent.setup();
  render(<App path="/ui/dev/gallery" />);
  return u;
}

describe("gallery", () => {
  it("renders every section and switches theme and density on <html>", async () => {
    const u = gallery();
    // A lazy chunk: it appears once loaded.
    expect(
      await screen.findByRole("heading", { level: 1, name: "Component gallery" })
    ).toBeInTheDocument();
    for (const name of [
      "Button",
      "StateLabel",
      "ProjectPicker",
      "Sortable (drag and drop)",
      "Live usage (from the API)",
    ]) {
      expect(screen.getByRole("heading", { name })).toBeInTheDocument();
    }
    expect(await screen.findByText("No usage in the last 7 days")).toBeInTheDocument();
    await u.click(screen.getByRole("radio", { name: "Dark" }));
    expect(document.documentElement.dataset.theme).toBe("dark");
    await u.click(screen.getByRole("radio", { name: "System theme" }));
    expect(document.documentElement.dataset.theme).toBeUndefined();
    await u.click(screen.getByRole("radio", { name: "Compact" }));
    expect(document.documentElement.dataset.density).toBe("compact");
  });

  it("the sortable demo moves a row with Move to…, the touch and keyboard path", async () => {
    const u = gallery();
    await screen.findByRole("list", { name: "Sortable queue" });
    const rows = () =>
      within(screen.getByRole("list", { name: "Sortable queue" }))
        .getAllByRole("listitem")
        .map((li) => li.textContent);
    expect(rows()[0]).toContain("axl-1");
    const row = screen.getByText("axl-3 DnD spike").closest("li");
    if (!row) throw new Error("no row");
    await u.click(within(row).getByRole("button", { name: "Move to…" }));
    await u.click(await screen.findByRole("menuitem", { name: "Move to top" }));
    expect(rows()[0]).toContain("axl-3");
    // The page CSP is style-src 'self': nothing may add a <style> element.
    expect(document.querySelectorAll("style")).toHaveLength(0);
  });

  it("the root is Home", () => {
    render(<App path="/ui/" />);
    expect(screen.getByRole("heading", { level: 1, name: "Home" })).toBeInTheDocument();
  });

  it("a page not in the React UI shows the placeholder", () => {
    render(<App path="/ui/elsewhere" />);
    expect(screen.getByRole("link", { name: "Open Usage" })).toHaveAttribute("href", "/ui/usage");
  });
});
