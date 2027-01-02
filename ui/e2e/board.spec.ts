import AxeBuilder from "@axe-core/playwright";
import { expect, open, seed, test } from "./fixtures";

const scan = async (page: import("@playwright/test").Page) =>
  (await new AxeBuilder({ page }).analyze()).violations.map(
    (v) => `${v.id}: ${v.nodes.map((n) => n.target.join(" ")).join(", ")}`
  );

test("the Board moves a card with Move to… @board @csp @axe @popups", async ({
  page,
  isMobile,
  violations,
}) => {
  await page.emulateMedia({ reducedMotion: "reduce" });
  await open(page, "/ui/board");
  const [title = ""] = await seed(page, ["Card move"]);
  const card = page.getByRole("article", { name: title });
  await expect(card).toBeVisible();
  if (isMobile) {
    // The phone's default: a list grouped by status, the Open group open.
    await expect(page.getByRole("button", { name: "Open · 1 card" })).toHaveAttribute(
      "aria-expanded",
      "true"
    );
  }
  expect(await scan(page)).toEqual([]);

  await card.getByRole("button", { name: `Move to…: ${title}` }).click();
  const sheet = page.getByRole("dialog", { name: `Move "${title}"` });
  await expect(sheet).toBeVisible();
  // Only an open task's moves.
  await expect(sheet.getByRole("button", { name: /^Move to / })).toHaveCount(2);
  await expect(sheet.getByRole("button", { name: "Move to Open" })).toHaveCount(0);
  if (isMobile) {
    const box = await sheet.boundingBox();
    expect(box?.width).toBe(390);
    expect(Math.round((box?.y ?? 0) + (box?.height ?? 0))).toBe(844);
  }
  expect(
    (await new AxeBuilder({ page }).include('[role="dialog"]').analyze()).violations.map(
      (v) => v.id
    )
  ).toEqual([]);
  await sheet.getByRole("button", { name: "Move to Backlog" }).click();
  await expect(page.getByText(`Moved "${title}": now backlog`)).toBeVisible();
  await expect(card).toHaveCount(0);
  expect(await violations()).toEqual([]);
});

test("the phone board shows one column at a time with ?phone=columns @board", async ({
  page,
  isMobile,
}) => {
  test.skip(!isMobile, "a phone layout");
  await open(page, "/ui/board");
  await seed(page, ["Phone columns"]);
  await page.goto("/ui/board?phone=columns");
  const tabs = page.getByRole("tablist", { name: "Board columns" });
  await expect(tabs.getByRole("tab", { name: "Open 1" })).toHaveAttribute("aria-selected", "true");
  await tabs.getByRole("tab", { name: /^Claimed/ }).click();
  await expect(tabs.getByRole("tab", { name: /^Claimed/ })).toHaveAttribute(
    "aria-selected",
    "true"
  );
});

test("the Queue reorders from the keyboard @board @csp @axe", async ({
  page,
  isMobile,
  violations,
}) => {
  await page.emulateMedia({ reducedMotion: "reduce" });
  await open(page, "/ui/board/queue");
  const [a = "", b = "", c = ""] = await seed(page, ["First", "Second", "Third"]);
  const list = page.getByRole("list", { name: "Normal priority" });
  await expect(list.getByRole("listitem")).toHaveCount(3);
  await expect(list.getByRole("listitem").first()).toContainText(a);
  expect(await scan(page)).toEqual([]);

  const row = (i: number) => list.getByRole("listitem").nth(i);
  if (!isMobile) {
    // A keyboard drag on the handle (dnd-kit): Space, ArrowDown, Space. No touch sensor, so
    // the phone has no handle.
    const id = async (i: number) =>
      (await row(i).getByRole("link").getAttribute("href"))?.split("/").pop() ?? "";
    const [first, second] = [await id(0), await id(1)];
    const handle = page.getByRole("button", { name: `Drag to reorder: ${a}` });
    await handle.focus();
    await page.keyboard.press("Space");
    await expect(handle).toHaveAttribute("aria-pressed", "true");
    // The lift is done once dnd-kit announces the row over its own place; keys before that
    // are lost.
    await expect(page.getByText(`moved over droppable area ${first}`)).toBeAttached();
    // dnd-kit measures the other rows a frame or two after the lift; a key before that
    // finds nothing below. A person is never this fast.
    await page.waitForTimeout(200);
    await page.keyboard.press("ArrowDown");
    await expect(page.getByText(`moved over droppable area ${second}`)).toBeAttached();
    await page.keyboard.press("Space");
    await expect(page.getByText(`"${a}" is now 2 of 3 in normal priority`)).toBeVisible();
    await expect(row(0)).toContainText(b);
  } else {
    await expect(page.getByRole("button", { name: `Drag to reorder: ${a}` })).toBeHidden();
    await page.getByRole("button", { name: `Move down: ${a}` }).click();
    await expect(page.getByText(`"${a}" is now 2 of 3 in normal priority`)).toBeVisible();
  }
  await expect(row(1)).toContainText(a);

  // Move down from the keyboard: Enter on the button; the focus stays on the moved row.
  await page.getByRole("button", { name: `Move down: ${a}` }).focus();
  await page.keyboard.press("Enter");
  await expect(page.getByText(`"${a}" is now 3 of 3 in normal priority`)).toBeVisible();
  await expect(row(1)).toContainText(c);
  await expect(row(2)).toContainText(a);
  await expect(page.getByRole("button", { name: `Move to top: ${a}` })).toBeFocused();
  await page.keyboard.press("Enter");
  await expect(page.getByText(`"${a}" is now 1 of 3 in normal priority`)).toBeVisible();
  await expect(row(0)).toContainText(a);
  expect(await violations()).toEqual([]);
});
