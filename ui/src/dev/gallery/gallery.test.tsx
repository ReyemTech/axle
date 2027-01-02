import { screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";
import { api } from "@/api/client";
import { App } from "@/App";
import { json, shellData } from "@/test/render";
import { render } from "@testing-library/react";

describe("gallery", () => {
  it("renders every section and switches theme and density on <html>", async () => {
    vi.spyOn(api, "GET").mockImplementation(((path: string) =>
      Promise.resolve(
        shellData(path) ?? { data: { from: "x", by_project: [] }, response: json({}) }
      )) as never);
    const u = userEvent.setup();
    render(<App path="/ui/dev/gallery" />);
    // A lazy chunk: it appears once loaded.
    expect(
      await screen.findByRole("heading", { level: 1, name: "Component gallery" })
    ).toBeInTheDocument();
    for (const name of ["Button", "StateLabel", "ProjectPicker", "Live usage (from the API)"]) {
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

  it("the root shows the placeholder page with a link to Usage", () => {
    render(<App path="/ui/" />);
    expect(screen.getByRole("link", { name: "Open Usage" })).toHaveAttribute("href", "/ui/usage");
  });
});
