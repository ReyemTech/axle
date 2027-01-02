import AxeBuilder from "@axe-core/playwright";
import { expect, mockNeeds, open, test } from "./fixtures";

test("Needs you: cards, an answer in a sheet, a release that asks first @needs", async ({
  page,
  isMobile,
  violations,
}) => {
  await page.emulateMedia({ reducedMotion: "reduce" });
  const posted = await mockNeeds(page);
  await open(page, "/ui/needs");
  await expect(page.getByText(/3 waiting on you/)).toBeVisible();
  const plan = page.getByRole("article", { name: "Approve plan: Board view" });
  await expect(plan.getByText("Waiting on you")).toBeVisible();

  // On a phone the cards stack one per row and keep their primary action on the card.
  const question = page.getByRole("article", { name: "Blocked on you: Pick a database" });
  if (isMobile) {
    const [a, b] = [await plan.boundingBox(), await question.boundingBox()];
    expect(a?.x).toBe(b?.x);
    expect(a?.width ?? 0).toBeGreaterThan(300);
  }
  expect((await new AxeBuilder({ page }).analyze()).violations.map((v) => v.id)).toEqual([]);

  // Answer opens a sheet (a bottom sheet on a phone); the choice comes first.
  await question.getByRole("button", { name: "Answer" }).click();
  const sheet = page.getByRole("dialog", { name: "Answer", exact: true });
  await expect(sheet.getByRole("button", { name: "Answer" })).toBeDisabled();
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
  await sheet.getByRole("radio", { name: "SQLite" }).click();
  await sheet.getByRole("button", { name: "Answer" }).click();
  await expect(sheet).toHaveCount(0);
  expect(posted.some((p) => p.endsWith("/answer"))).toBe(true);
  // Its toast sits over the bottom of a phone screen until dismissed.
  const toast = page.getByRole("dialog", { name: "Answer: done" });
  await expect(toast).toBeVisible();
  if (isMobile) await toast.getByRole("button", { name: "Dismiss" }).click();

  // Release names what it does and where unpushed work stays.
  await page
    .getByRole("article", { name: "Stalled: Rotate keys" })
    .getByRole("button", { name: "Release the task" })
    .click();
  const confirm = page.getByRole("alertdialog", { name: "Release the task?" });
  await expect(confirm.getByText(/mac:\/work\/keys/)).toBeVisible();
  await confirm.getByRole("button", { name: "Release the task" }).click();
  await expect.poll(() => posted.some((p) => p.includes("/stalls/task/"))).toBe(true);

  // Snooze is in More actions.
  await plan.getByRole("button", { name: "More actions" }).click();
  await page.getByRole("menuitem", { name: "Snooze for 1 hour" }).click();
  await expect.poll(() => posted.some((p) => p.endsWith("/needs/hide"))).toBe(true);
  expect(await violations()).toEqual([]);
});
