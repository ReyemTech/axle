import type { Locator, Page } from "@playwright/test";
import { expect, open, test } from "./fixtures";

/** The box must be wider than its longest word (no word-per-line popups) and on screen. */
async function fits(page: Page, popup: Locator) {
  await expect(popup).toBeVisible();
  // Past the enter transition (motion.fast).
  await page.waitForTimeout(200);
  const box = await popup.boundingBox();
  if (!box) throw new Error("the popup has no box");
  const longest = await popup.evaluate((el) => {
    const canvas = document.createElement("canvas").getContext("2d");
    if (!canvas) return 0;
    let widest = 0;
    const walker = document.createTreeWalker(el, NodeFilter.SHOW_TEXT);
    for (let n = walker.nextNode(); n; n = walker.nextNode()) {
      const parent = n.parentElement;
      if (!parent) continue;
      const s = getComputedStyle(parent);
      canvas.font = `${s.fontWeight} ${s.fontSize} ${s.fontFamily}`;
      for (const word of (n.textContent ?? "").split(/\s+/)) {
        widest = Math.max(widest, canvas.measureText(word).width);
      }
    }
    return widest;
  });
  expect(box.width).toBeGreaterThan(longest);
  const view = page.viewportSize();
  if (!view) throw new Error("no viewport");
  expect(box.x).toBeGreaterThanOrEqual(0);
  expect(box.y).toBeGreaterThanOrEqual(0);
  expect(box.x + box.width).toBeLessThanOrEqual(view.width + 0.5);
  expect(box.y + box.height).toBeLessThanOrEqual(view.height + 0.5);
}

test.describe("popups are wide enough and on screen @popups", () => {
  test.beforeEach(async ({ page }) => {
    await open(page, "/ui/dev/gallery");
  });

  test("tooltip, on hover and on focus", async ({ page }) => {
    const trigger = page.getByRole("button", { name: "Hover for a tooltip" });
    await trigger.hover();
    await fits(page, page.getByText("Extra words on hover"));
    await page.mouse.move(0, 0);
    await trigger.focus();
    await fits(page, page.getByText("Extra words on hover"));
  });

  test("tooltip, on a tap", async ({ page, isMobile }) => {
    test.skip(!isMobile, "a touch screen only");
    await page.getByRole("button", { name: "Hover for a tooltip" }).tap();
    await fits(page, page.getByText("Extra words on hover"));
  });

  test("select", async ({ page }) => {
    await page.getByRole("combobox", { name: "Stage" }).click();
    await fits(page, page.getByRole("listbox"));
  });

  test("menu", async ({ page }) => {
    const section = page.locator("section", { hasText: "DropdownMenu and Toast" });
    await section.getByRole("button", { name: "More actions" }).click();
    await fits(page, page.getByRole("menu"));
  });

  test("dialog, a bottom sheet on a phone", async ({ page, isMobile }) => {
    await page.getByRole("button", { name: "Open dialog" }).click();
    const dialog = page.getByRole("dialog");
    await fits(page, dialog);
    if (isMobile) {
      const box = await dialog.boundingBox();
      expect(box?.width).toBe(390);
      expect(Math.round((box?.y ?? 0) + (box?.height ?? 0))).toBe(844);
    }
  });

  test("a touch screen gets 44px targets", async ({ page, isMobile }) => {
    const box = await page.getByRole("button", { name: "Open dialog" }).boundingBox();
    expect(box?.height).toBe(isMobile ? 44 : 30);
  });
});
