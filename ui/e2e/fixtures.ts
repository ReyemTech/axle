import { randomUUID } from "node:crypto";
import { test as base, expect, type Page } from "@playwright/test";
import { seedAgent } from "./seed";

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
export const PAGES = ["/ui/usage", "/ui/chat", "/ui/board", "/ui/board/queue", "/ui/dev/gallery"];

export async function open(page: Page, path: string) {
  const errors: string[] = [];
  page.on("pageerror", (e) => errors.push(e.message));
  await page.goto(path);
  await expect(page.getByRole("heading", { level: 1 }).first()).toBeVisible();
  expect(errors).toEqual([]);
}

/**
 * A project of its own (an agent registers it, `seedAgent`),
 * `titles` as its tasks, oldest first, and the page's scope set to it; then reloads. The page
 * must show a React page (its CSRF token). Returns the titles, made unique to this test.
 */
export async function seed(page: Page, titles: string[]): Promise<string[]> {
  const key = `github.com/e2e/${randomUUID().slice(0, 8)}`;
  await seedAgent(page.request, `board-${key.slice(-8)}`, key);
  const tag = key.slice(-8);
  const unique = titles.map((t) => `${t} ${tag}`);
  await page.evaluate(
    async ({ key, unique }) => {
      const csrf = document.querySelector<HTMLMetaElement>('meta[name="csrf-token"]')?.content;
      const headers = { "Content-Type": "application/json", "X-CSRF-Token": csrf ?? "" };
      // The page under test's own fetch, as its UI would send it.
      // eslint-disable-next-line no-restricted-globals
      const send = fetch;
      for (const title of unique) {
        const r = await send("/ui/api/v1/operator/tasks", {
          method: "POST",
          headers,
          body: JSON.stringify({ project: key, title }),
        });
        if (!r.ok) throw new Error(await r.text());
      }
      const list = (await (await send("/ui/api/v1/operator/projects")).json()) as {
        projects: { id: string; key: string }[];
      };
      const id = list.projects.find((p) => p.key === key)?.id ?? "";
      await send("/ui/scope", {
        method: "POST",
        redirect: "manual",
        headers: {
          "Content-Type": "application/x-www-form-urlencoded",
          "X-CSRF-Token": csrf ?? "",
        },
        body: new URLSearchParams({ project: id }).toString(),
      });
    },
    { key, unique }
  );
  await page.reload();
  return unique;
}
