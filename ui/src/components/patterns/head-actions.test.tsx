import { screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";
import { renderApp } from "@/test/render";
import { HeadActions } from "./head-actions";

describe("HeadActions", () => {
  it("shows every action wide, and the primary plus More actions narrow", async () => {
    const refresh = vi.fn();
    const classic = vi.fn();
    const { container } = renderApp(
      <HeadActions
        actions={[
          { label: "Refresh", onSelect: refresh, primary: true },
          { label: "Open the classic page", onSelect: classic },
        ]}
      />
    );
    const wide = container.children[0] as HTMLElement;
    const narrow = container.children[1] as HTMLElement;
    expect(wide).toHaveClass("hidden", "@min-[40rem]:flex");
    expect(
      within(wide)
        .getAllByRole("button")
        .map((b) => b.textContent)
    ).toEqual(["Refresh", "Open the classic page"]);
    expect(narrow).toHaveClass("@min-[40rem]:hidden");
    const more = within(narrow).getByRole("button", { name: "More actions" });
    await userEvent.click(within(narrow).getByRole("button", { name: "Refresh" }));
    expect(refresh).toHaveBeenCalledOnce();
    await userEvent.click(more);
    await userEvent.click(await screen.findByRole("menuitem", { name: "Open the classic page" }));
    expect(classic).toHaveBeenCalledOnce();
  });

  it("needs no menu when the primary is the only action", () => {
    renderApp(<HeadActions actions={[{ label: "Start", onSelect: vi.fn(), primary: true }]} />);
    expect(screen.queryByRole("button", { name: "More actions" })).toBeNull();
  });
});
