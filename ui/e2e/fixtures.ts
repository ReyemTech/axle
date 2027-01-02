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
export const PAGES = ["/ui/usage", "/ui/chat", "/ui/backlog", "/ui/dev/gallery"];

export async function open(page: Page, path: string) {
  const errors: string[] = [];
  page.on("pageerror", (e) => errors.push(e.message));
  await page.goto(path);
  await expect(page.getByRole("heading", { level: 1 }).first()).toBeVisible();
  expect(errors).toEqual([]);
}
