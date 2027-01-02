// The task page against a real `axl serve` (the shell, the CSP, the bundle), with the task's
// own reads answered here: a seeded task in a given state, without an agent to drive it.
import AxeBuilder from "@axe-core/playwright";
import type { Page, Route } from "@playwright/test";
import { expect, open, test } from "./fixtures";

const ID = "01900000-0000-7000-8000-00003f9c2a1e";
const AGENT = "01900000-0000-7000-8000-0000000000a1";
const API = "/ui/api/v1/operator";

const task = (over: object) => ({
  id: ID,
  project_id: "p1",
  title: "Move session storage to the new Postgres cluster",
  body: "",
  status: "planning",
  plan_state: "submitted",
  requires_plan: true,
  plan_only: false,
  priority: "high",
  version: 3,
  created_at: "2027-01-02T09:00:00Z",
  updated_at: "2027-01-02T09:00:00Z",
  options: [],
  size: "L",
  requirements: [],
  owner_agent_id: AGENT,
  owner_session_id: "s1",
  ...over,
});

const PLAN = {
  id: "m1",
  body: "1. Add a read-only **replica** and backfill sessions.\n2. Switch writes behind the `sessions.pg` flag.\n3. Drop the old table one release later.",
  created_at: "2027-01-02T09:10:00Z",
  importance: "normal",
  kind: "plan",
  options: [],
  to: "human",
  from_agent_id: AGENT,
};

const pr = (n: number, title: string) => ({
  number: n,
  title,
  repo: "acme/web-app",
  url: `https://github.com/acme/web-app/pull/${n}`,
  head_sha: "abc",
  high_paths: [],
  in_run: true,
  ready: true,
  risk: "low",
  state: "ready",
  task_id: ID,
});

const detail = (t: object, rest: object = {}) => ({
  task: task(t),
  plan_specs: [],
  agents: [{ id: AGENT, host: "build-01", harness: "codex" }],
  events: [],
  thread: [],
  projects: [],
  related: [],
  prs: [],
  ...rest,
});

const SEEDS = {
  plan: detail({}, { plan: PLAN, thread: [PLAN] }),
  pr: detail(
    { status: "review", plan_state: "approved" },
    {
      prs: [
        {
          number: 411,
          repo: "acme/web-app",
          state: "open",
          url: "https://github.com/acme/web-app/pull/411",
          auto_merge_paused: false,
        },
        {
          number: 412,
          repo: "acme/web-app",
          state: "open",
          url: "https://github.com/acme/web-app/pull/412",
          auto_merge_paused: false,
        },
      ],
    }
  ),
};

const MERGE = {
  state: "ready",
  task_id: ID,
  fingerprint: "fp1",
  ready: 2,
  total: 2,
  risk: "low",
  approval_required: false,
  button: "Merge 2 PRs",
  reasons: [],
  prs: [pr(411, "Tax lines in the checkout API"), pr(412, "Render tax per line item")],
};

/** Serves the seeded task's reads and records its writes. */
async function seed(page: Page, which: keyof typeof SEEDS) {
  const writes: { path: string; body: unknown }[] = [];
  const reply = (route: Route, body: unknown) =>
    route.fulfill({ status: 200, contentType: "application/json", body: JSON.stringify(body) });
  await page.route(`**${API}/projects`, (r) =>
    reply(r, {
      projects: [
        {
          id: "p1",
          key: "github.com/acme/platform-infra",
          display_name: "platform-infra",
          hidden: false,
        },
      ],
    })
  );
  await page.route(`**${API}/tasks/${ID}**`, (route) => {
    const req = route.request();
    const path = new URL(req.url()).pathname.replace(`${API}/tasks/${ID}`, "");
    if (req.method() !== "GET") {
      writes.push({ path, body: req.postDataJSON() });
      return reply(route, {});
    }
    if (path === "") return reply(route, SEEDS[which]);
    if (path === "/events") return reply(route, { events: [] });
    if (path === "/children") return reply(route, { tasks: [] });
    if (path === "/merge") return reply(route, MERGE);
    return route.fulfill({ status: 404, body: JSON.stringify({ error: "unknown" }) });
  });
  return writes;
}

const URL_ = `/ui/tasks/${ID}`;

test("the task page approves a seeded plan @task @csp", async ({ page, violations }) => {
  const writes = await seed(page, "plan");
  await open(page, URL_);
  await expect(page.getByRole("heading", { level: 1 })).toHaveText(/Move session storage/);
  await page.getByRole("button", { name: "Approve plan…" }).locator("visible=true").first().click();
  const dialog = page.getByRole("dialog", { name: "Approve plan" });
  await expect(dialog.getByText("replica")).toBeVisible();
  await dialog.getByLabel("Note to the agent (optional)").fill("Go ahead.");
  await dialog.getByRole("button", { name: "Approve plan" }).click();
  await expect
    .poll(() => writes)
    .toContainEqual({
      path: "/plan/approve",
      body: { plan: "m1", option: null, note: "Go ahead." },
    });
  await expect(page.getByText("Plan approved")).toBeVisible();
  expect(await violations()).toEqual([]);
});

test("the task page opens the Merge modal for a 2-PR stack @task @csp", async ({
  page,
  violations,
}) => {
  await seed(page, "pr");
  await open(page, URL_);
  await page.getByRole("button", { name: "Merge…" }).locator("visible=true").first().click();
  const dialog = page.getByRole("dialog", { name: "Merge" });
  await expect(dialog.getByText("Render tax per line item").first()).toBeVisible();
  await expect(dialog.getByRole("button", { name: "Merge 2 PRs" })).toBeEnabled();
  // A bottom sheet on a phone, a sheet on the right otherwise: on screen either way.
  const box = await dialog.boundingBox();
  const view = page.viewportSize();
  expect(box && view && box.x >= 0 && box.x + box.width <= view.width + 0.5).toBe(true);
  await dialog.getByRole("button", { name: "Close" }).click();
  await expect(dialog).toHaveCount(0);
  expect(await violations()).toEqual([]);
});

test("the task page has no axe violations, with a modal open too @task @axe", async ({ page }) => {
  await page.emulateMedia({ reducedMotion: "reduce" });
  await seed(page, "plan");
  await open(page, URL_);
  await expect(page.getByText("acme › platform-infra")).toBeVisible();
  const scan = async () =>
    (await new AxeBuilder({ page }).analyze()).violations.map(
      (v) => `${v.id}: ${v.nodes.map((n) => n.target.join(" ")).join(", ")}`
    );
  expect(await scan()).toEqual([]);
  await page.getByRole("button", { name: "Approve plan…" }).locator("visible=true").first().click();
  await expect(page.getByRole("dialog", { name: "Approve plan" })).toBeVisible();
  expect(await scan()).toEqual([]);
});

test("the task page's More actions menu fits on screen @task @popups", async ({ page }) => {
  await seed(page, "plan");
  await open(page, URL_);
  await page.getByRole("button", { name: "More actions" }).locator("visible=true").click();
  const menu = page.getByRole("menu");
  await expect(menu.getByRole("menuitem", { name: "Cancel task…" })).toBeVisible();
  await page.waitForTimeout(200);
  const box = await menu.boundingBox();
  const view = page.viewportSize();
  if (!box || !view) throw new Error("no box");
  expect(box.x).toBeGreaterThanOrEqual(0);
  expect(box.x + box.width).toBeLessThanOrEqual(view.width + 0.5);
  expect(box.y + box.height).toBeLessThanOrEqual(view.height + 0.5);
});
