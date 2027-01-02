import { execFileSync } from "node:child_process";
import AxeBuilder from "@axe-core/playwright";
import type { Page } from "@playwright/test";
import { expect, open, test } from "./fixtures";

const PROJECT = "github.com/e2e/backlog";

/** A project to park tasks in: a fresh database has none until an agent registers. */
test.beforeAll(async ({ request }) => {
  const out = execFileSync(
    process.env.AXL_E2E_BIN ?? "axl",
    ["token", "create", "--label", "e2e"],
    {
      env: { ...process.env, DATABASE_URL: `sqlite://${process.env.AXL_E2E_DB ?? ""}?mode=rwc` },
      encoding: "utf8",
    }
  );
  const token = /axl_[A-Za-z0-9_-]+/.exec(out)?.[0];
  if (!token) throw new Error(`no token in: ${out}`);
  const res = await request.post("/v1/register", {
    headers: { Authorization: `Bearer ${token}` },
    data: { session_id: crypto.randomUUID(), host: "e2e", harness: "script", project_key: PROJECT },
  });
  expect(res.ok()).toBe(true);
});

/** Parks a task through the page's own API (cookie, CSRF header, same origin). */
async function park(page: Page, title: string) {
  const csrf = await page.locator('meta[name="csrf-token"]').getAttribute("content");
  const res = await page.request.post("/ui/api/v1/operator/tasks", {
    headers: { "X-CSRF-Token": csrf ?? "", Origin: new URL(page.url()).origin },
    data: { project: PROJECT, title, backlog: true },
  });
  expect(res.ok(), await res.text()).toBe(true);
}

test("select two parked tasks and start them @backlog @axe", async ({
  page,
  isMobile,
  violations,
}) => {
  await page.emulateMedia({ reducedMotion: "reduce" });
  await open(page, "/ui/backlog");
  // Each run (desktop, phone) works on its own two tasks in the shared database.
  const word = `e2e${String(Date.now())}${isMobile ? "phone" : "desk"}`;
  await park(page, `${word} one`);
  await park(page, `${word} two`);
  await page.reload();
  await page.getByRole("searchbox", { name: "Filter" }).fill(word);
  await expect(page.getByRole("link", { name: `${word} two` })).toBeVisible();
  expect((await new AxeBuilder({ page }).analyze()).violations.map((v) => v.id)).toEqual([]);

  if (isMobile) {
    await page.getByRole("button", { name: "Select", exact: true }).click();
    await page.getByRole("checkbox", { name: `Select: ${word} one` }).click();
    await page.getByRole("checkbox", { name: `Select: ${word} two` }).click();
    const bar = page.getByRole("region", { name: "Selected tasks" });
    await expect(bar).toContainText("2 selected");
    await bar.getByRole("button", { name: "Start 2 tasks…" }).click();
  } else {
    await page.getByRole("checkbox", { name: "Select all shown" }).click();
    await expect(page.getByText("2 tasks selected.")).toBeVisible();
    await page.getByRole("button", { name: "Start 2 tasks…" }).click();
  }
  const dialog = page.getByRole("alertdialog", { name: "Start 2 tasks?" });
  await dialog.getByRole("button", { name: "Start 2 tasks" }).click();
  await expect(page.getByText("2 started")).toBeVisible();
  await expect(page.getByRole("link", { name: `${word} one` })).toHaveCount(0);
  expect(await violations()).toEqual([]);
});

test("a ?project= in the URL wins over the remembered scope @backlog", async ({
  page,
  isMobile,
}) => {
  await open(page, `/ui/backlog?project=${PROJECT}`);
  await expect(page.locator('meta[name="axl-scope"]')).not.toHaveAttribute("content", "");
  if (isMobile) await page.getByRole("button", { name: "Menu" }).click();
  await expect(page.getByRole("button", { name: /^Scope: .*backlog/ })).toBeVisible();
});
