import AxeBuilder from "@axe-core/playwright";
import { expect, open, test } from "./fixtures";

const scan = async (page: import("@playwright/test").Page) =>
  (await new AxeBuilder({ page }).analyze()).violations.map(
    (v) => `${v.id}: ${v.nodes.map((n) => n.target.join(" ")).join(", ")}`
  );

test("Usage has no axe violations @axe", async ({ page }) => {
  await open(page, "/ui/usage");
  await expect(page.getByRole("status")).toHaveCount(0);
  expect(await scan(page)).toEqual([]);
});

for (const theme of ["Light", "Dark"]) {
  test(`the gallery in the ${theme.toLowerCase()} theme has no axe violations @axe`, async ({
    page,
  }) => {
    // No colour transitions (the motion tokens are 0ms): axe reads the settled colours, not
    // a button halfway through the theme switch.
    await page.emulateMedia({ reducedMotion: "reduce" });
    await open(page, "/ui/dev/gallery");
    await page.getByRole("radio", { name: theme }).click();
    await expect(page.locator("html")).toHaveAttribute("data-theme", theme.toLowerCase());
    expect(await scan(page)).toEqual([]);
  });
}
