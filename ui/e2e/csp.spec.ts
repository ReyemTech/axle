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
    } else {
      await page.getByRole("combobox").first().click();
      await page.getByRole("option", { name: "Last 30 days" }).click();
      await expect(page).toHaveURL(/days=30/);
    }
    expect(await violations()).toEqual([]);
  });
}
