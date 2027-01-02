import { expect, open, test } from "./fixtures";

const now = () => new Date().toISOString();
const long = {
  id: "a1",
  harness: "claude-code",
  host: "macmini-build-host-with-a-long-name",
  project_id: null,
  session_id: "s1",
  account: "work",
  live: true,
  last_seen_at: now(),
  last_activity_at: now(),
  last_tool: "Bash",
  current_task: {
    id: "00000000-0000-0000-0000-000000000001",
    title:
      "A very long current task title that runs well past the width of any agent row on Home, so the row has to wrap it onto more lines rather than squeeze its other parts into a narrow strip",
  },
  woken_at: now(),
  woken_task: { id: "00000000-0000-0000-0000-000000000001", title: "the same long task" },
  skills: Array.from({ length: 6 }, (_, i) => `skill-${i} 1a2b3c4d5e6f from acme/skills@b1c2d3e`),
};

test("Home: sections, and a long agent row wraps instead of collapsing @home", async ({
  page,
  isMobile,
  violations,
}) => {
  await page.route("**/ui/api/v1/operator/agents*", (route) =>
    route.fulfill({ json: { agents: [long, { ...long, id: "a2", live: false }] } })
  );
  await open(page, "/ui/");
  await expect(page.getByRole("heading", { level: 1, name: "Home" })).toBeVisible();
  for (const name of ["Attention", "Agents: 1 live", "Recent"])
    await expect(page.getByRole("heading", { level: 2, name })).toBeVisible();
  await expect(page.getByText("Nothing waits on you.")).toBeVisible();

  const row = page.getByRole("list", { name: "Live agents" }).getByRole("listitem").first();
  const rowBox = await row.boundingBox();
  if (!rowBox) throw new Error("no agent row");
  // No part of the row is squeezed into a strip: each is at least as wide as its widest word
  // (or the row), and the task line takes the row's full width.
  const parts = await row.evaluate((li) =>
    [...li.children].map((el) => {
      const canvas = document.createElement("canvas").getContext("2d");
      const s = getComputedStyle(el);
      if (canvas) canvas.font = `${s.fontWeight} ${s.fontSize} ${s.fontFamily}`;
      const widest = Math.max(
        ...el.textContent.split(/\s+/).map((w) => canvas?.measureText(w).width ?? 0)
      );
      return { width: el.getBoundingClientRect().width, widest, task: el.matches("[data-part]") };
    })
  );
  const inner = rowBox.width - 1;
  for (const p of parts) expect(p.width + 1).toBeGreaterThanOrEqual(Math.min(p.widest, inner));
  const task = parts.find((p) => p.task);
  expect(task?.width ?? 0).toBeGreaterThan(rowBox.width * 0.9);
  // It wrapped: far taller than one line, and nothing overflows the page sideways.
  expect(rowBox.height).toBeGreaterThan(60);
  const overflow = await page.evaluate(
    () => document.documentElement.scrollWidth - document.documentElement.clientWidth
  );
  expect(overflow).toBeLessThanOrEqual(0);

  await page.getByRole("button", { name: "Show 1 stale" }).click();
  await expect(page.getByRole("list", { name: "Show 1 stale" })).toBeVisible();
  if (isMobile) {
    const box = await page.getByRole("heading", { level: 2, name: "Recent" }).boundingBox();
    expect(box?.x ?? 99).toBeLessThan(40);
  }
  expect(await violations()).toEqual([]);
});
