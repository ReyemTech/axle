import AxeBuilder from "@axe-core/playwright";
import { expect, open, test } from "./fixtures";

test("the shell: counts, palette by keyboard, scope switch and navigation @shell", async ({
  page,
  isMobile,
  violations,
}) => {
  // No transitions: axe reads settled colours, and no dialog is caught halfway.
  await page.emulateMedia({ reducedMotion: "reduce" });
  await open(page, "/ui/usage");
  // The counts stay visible at every width, in words.
  await expect(page.getByRole("link", { name: /\d+ need you/ }).first()).toBeVisible();

  // Ctrl K opens the palette with the field focused; Esc closes it and returns focus.
  await page.keyboard.press("Control+k");
  const palette = page.getByRole("dialog", { name: "Search or jump" });
  await expect(palette.getByRole("combobox")).toBeFocused();
  expect(
    (await new AxeBuilder({ page }).include('[role="dialog"]').analyze()).violations.map(
      (v) => v.id
    )
  ).toEqual([]);
  await page.keyboard.press("Escape");
  await expect(palette).toHaveCount(0);

  // ? lists the keys.
  await page.keyboard.press("?");
  await expect(page.getByRole("dialog", { name: "Keyboard shortcuts" })).toBeVisible();
  await page.keyboard.press("Escape");

  // The scope switch posts the classic form and stays on the page.
  if (isMobile) await page.getByRole("button", { name: "Menu" }).click();
  await page.getByRole("button", { name: "Scope: All projects" }).click();
  const posted = page.waitForResponse((r) => r.url().endsWith("/ui/scope"));
  await page.getByRole("dialog", { name: "Project scope" }).getByRole("option").first().click();
  expect([0, 303]).toContain((await posted).status());
  await expect(page).toHaveURL(/\/ui\/usage/);
  if (isMobile) await page.keyboard.press("Escape");
  await expect(page.getByRole("dialog")).toHaveCount(0);

  // Enter on a page in the palette goes there.
  await page.keyboard.press("Control+k");
  await expect(palette.getByRole("combobox")).toBeFocused();
  await page.keyboard.type("board");
  await expect(palette.getByRole("option", { name: /Board/ })).toBeVisible();
  await page.keyboard.press("Enter");
  await expect(page).toHaveURL(/\/ui\/board$/);
  expect(await violations()).toEqual([]);
});
