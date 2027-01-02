import { PAGES, expect, open, test } from "./fixtures";

for (const path of PAGES) {
  test(`${path} loads and is used without a CSP violation @csp`, async ({ page, violations }) => {
    await open(page, path);
    if (path === "/ui/dev/gallery") {
      // Every popup primitive adds its layer: none may need an inline <style>.
      await page.getByRole("button", { name: "Open dialog" }).click();
      await page.getByRole("dialog").getByRole("button", { name: "Close" }).click();
      await page.getByRole("combobox", { name: "Stage" }).click();
      await page.getByRole("option").last().click();
      await expect(page.getByRole("listbox")).toHaveCount(0);
      await page.getByRole("button", { name: "Hover for a tooltip" }).hover();
      await page.getByRole("button", { name: "Success toast" }).click();
      // Drag and drop (dnd-kit): a keyboard drag, then "Move to…", the touch path.
      const queue = page.getByRole("list", { name: "Sortable queue" });
      const handle = page.getByRole("button", { name: "Reorder axl-1 Board view" });
      await handle.focus();
      // Each key waits for dnd-kit to act on it (the next frame).
      const said = (text: RegExp) => expect(page.getByText(text)).toBeAttached();
      await page.keyboard.press("Space");
      await expect(handle).toHaveAttribute("aria-pressed", "true");
      await page.keyboard.press("ArrowDown");
      await said(/moved over droppable area axl-2/);
      await page.keyboard.press("Space");
      await said(/was dropped over droppable area axl-2/);
      await expect(queue.getByRole("listitem").nth(1)).toContainText("axl-1");
      await queue
        .getByRole("listitem")
        .filter({ hasText: "axl-3" })
        .getByRole("button", { name: "Move to…" })
        .click();
      await page.getByRole("menuitem", { name: "Move to top" }).click();
      await expect(queue.getByRole("listitem").first()).toContainText("axl-3");
    } else if (path === "/ui/chat") {
      await page.getByRole("searchbox", { name: "Search agents" }).fill("nobody");
      // "No agent matches.", or "No agents yet." before another test has seeded one.
      await expect(page.getByRole("status").filter({ hasText: /^No agent/ })).toBeVisible();
    } else if (path === "/ui/backlog") {
      await expect(
        page.getByRole("heading", { name: /Nothing in the backlog|Parked/ })
      ).toBeVisible();
    } else if (path === "/ui/needs") {
      // A fresh server has no cards: its empty state.
      await expect(page.getByText("Nothing needs you right now.")).toBeVisible();
    } else {
      await page.getByRole("combobox").first().click();
      await page.getByRole("option", { name: "Last 30 days" }).click();
      await expect(page).toHaveURL(/days=30/);
    }
    expect(await violations()).toEqual([]);
  });
}
