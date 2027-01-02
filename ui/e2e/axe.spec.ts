import AxeBuilder from "@axe-core/playwright";
import { randomUUID } from "node:crypto";
import { expect, mockNeeds, open, test } from "./fixtures";
import { seedAgent } from "./seed";

const scan = async (page: import("@playwright/test").Page) =>
  (await new AxeBuilder({ page }).analyze()).violations.map(
    (v) => `${v.id}: ${v.nodes.map((n) => n.target.join(" ")).join(", ")}`
  );

test("Usage has no axe violations @axe", async ({ page }) => {
  await open(page, "/ui/usage");
  await expect(page.getByRole("status")).toHaveCount(0);
  expect(await scan(page)).toEqual([]);
});

test("Chat has no axe violations @axe", async ({ page, request }) => {
  const { host } = await seedAgent(request, `axe-${randomUUID().slice(0, 8)}`);
  await open(page, "/ui/chat");
  await page.getByRole("searchbox", { name: "Search agents" }).fill(host);
  expect(await scan(page)).toEqual([]);
  await page.getByRole("link", { name: new RegExp(host) }).click();
  await expect(page.getByRole("textbox", { name: /Message/ })).toBeVisible();
  expect(await scan(page)).toEqual([]);
});

test("Backlog has no axe violations @axe", async ({ page }) => {
  await open(page, "/ui/backlog");
  await expect(page.getByRole("heading", { name: /Nothing in the backlog|Parked/ })).toBeVisible();
  expect(await scan(page)).toEqual([]);
});

test("Needs you with cards has no axe violations @axe", async ({ page }) => {
  await page.emulateMedia({ reducedMotion: "reduce" });
  await mockNeeds(page);
  await open(page, "/ui/needs");
  await expect(page.getByRole("article").first()).toBeVisible();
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
