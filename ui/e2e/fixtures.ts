import { test as base, expect, type Page } from "@playwright/test";

declare global {
  interface Window {
    __cspViolations: string[];
  }
}

/** A page that records every CSP violation from before its first script runs. */
export const test = base.extend<{ violations: () => Promise<string[]> }>({
  violations: async ({ page }, provide) => {
    await page.addInitScript(() => {
      window.__cspViolations = [];
      document.addEventListener("securitypolicyviolation", (e) => {
        window.__cspViolations.push(`${e.violatedDirective} ${e.blockedURI}`);
      });
    });
    const console: string[] = [];
    page.on("console", (m) => {
      if (/Content Security Policy|Refused to/i.test(m.text())) console.push(m.text());
    });
    await provide(async () => [...(await page.evaluate(() => window.__cspViolations)), ...console]);
  },
});

export { expect };

/** The React pages under test: each must load without a script error. */
export const PAGES = ["/ui/usage", "/ui/chat", "/ui/backlog", "/ui/needs", "/ui/dev/gallery"];

export async function open(page: Page, path: string) {
  const errors: string[] = [];
  page.on("pageerror", (e) => errors.push(e.message));
  await page.goto(path);
  await expect(page.getByRole("heading", { level: 1 }).first()).toBeVisible();
  expect(errors).toEqual([]);
}

const card = (over: Record<string, unknown>) => ({
  key: "plan:t1",
  fingerprint: "f1",
  need: "plan",
  label: "Approve plan",
  decision: true,
  title: "Board view",
  task_id: "00000000-0000-7000-8000-000000000001",
  plan_id: "00000000-0000-7000-8000-000000000002",
  message_id: null,
  request_version: null,
  project_key: "github.com/acme/api",
  preview: null,
  since: new Date(Date.now() - 2 * 3_600_000).toISOString(),
  ask: null,
  options: [],
  question_revision: null,
  stale_at: null,
  stale: false,
  merge: null,
  pending_spec_change: null,
  href: "/ui/tasks/00000000-0000-7000-8000-000000000001",
  agent: "claude",
  priority: "normal",
  plan_body: "1. Add the board view\n2. Test it on a phone",
  plan_only: false,
  quick_replies: [],
  importance: "normal",
  reply_to: null,
  reply_subject: null,
  reply_task_id: null,
  pr_url: null,
  stall: null,
  stall_line: null,
  lost_work: null,
  change_id: null,
  autonomy_project: null,
  ...over,
});

/** Needs you with a plan, a question and a stalled task: a fresh server has no cards. */
export const NEEDS = {
  needs: [
    card({}),
    card({
      key: "blocked:t2",
      need: "blocked",
      label: "Blocked on you",
      title: "Pick a database",
      plan_id: null,
      plan_body: null,
      ask: "Which database should the board read from?",
      options: ["Postgres", "SQLite"],
      question_revision: 1,
      priority: "high",
    }),
    card({
      key: "stalled:task:t3",
      need: "stalled",
      label: "Stalled",
      decision: false,
      title: "Rotate keys",
      plan_id: null,
      plan_body: null,
      preview: "Claimed task · No activity for 45m",
      stall: { kind: "task", id: "00000000-0000-7000-8000-000000000003", can_redispatch: false },
      lost_work: "mac:/work/keys",
    }),
  ],
  snoozed: [],
  dismissed: [],
};

/** Serves `NEEDS` in place of the server's, and answers every Needs you write with ok. */
export async function mockNeeds(page: Page): Promise<string[]> {
  const posted: string[] = [];
  await page.route("**/ui/api/v1/operator/needs", (r) => r.fulfill({ json: NEEDS }));
  await page.route(/\/ui\/api\/v1\/operator\/((tasks|stalls)\/|needs\/hide$)/, async (r) => {
    if (r.request().method() !== "POST") return r.fallback();
    posted.push(new URL(r.request().url()).pathname);
    return r.fulfill({ json: { ok: true } });
  });
  return posted;
}
