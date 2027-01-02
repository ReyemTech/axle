import { mkdtempSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { defineConfig, devices } from "@playwright/test";

// The specs run against a real `axl serve` (SQLite, no sign-in, the gallery on) that embeds
// the built bundle: build it with `VITE_GALLERY=1 npm run build`, then `AXL_REQUIRE_UI=1
// cargo build --bin axl` at the repo root. AXL_E2E_BIN names another binary.
const port = Number(process.env.AXL_E2E_PORT ?? 7431);
// Set once in the runner: the workers load this file again and inherit its environment, so
// a spec that seeds data (e2e/seed.ts) reaches the same database and binary.
process.env.AXL_E2E_DB ??= join(mkdtempSync(join(tmpdir(), "axl-e2e-")), "axl.db");
process.env.AXL_E2E_BIN ??= resolve(import.meta.dirname, "../target/debug/axl");
const db = process.env.AXL_E2E_DB;
const bin = process.env.AXL_E2E_BIN;

export default defineConfig({
  testDir: "e2e",
  fullyParallel: true,
  forbidOnly: Boolean(process.env.CI),
  retries: process.env.CI ? 1 : 0,
  reporter: process.env.CI ? [["list"], ["html", { open: "never" }]] : "list",
  use: { baseURL: `http://127.0.0.1:${port}`, trace: "retain-on-failure" },
  projects: [
    {
      name: "desktop",
      use: { ...devices["Desktop Chrome"], viewport: { width: 1280, height: 800 } },
    },
    {
      name: "phone",
      use: {
        ...devices["Desktop Chrome"],
        viewport: { width: 390, height: 844 },
        isMobile: true,
        hasTouch: true,
      },
    },
  ],
  webServer: {
    command: `"${bin}" serve`,
    url: `http://127.0.0.1:${port}/readyz`,
    reuseExistingServer: false,
    timeout: 60_000,
    env: {
      DATABASE_URL: `sqlite://${db}?mode=rwc`,
      AXL_BIND: `127.0.0.1:${port}`,
      AXL_UI_AUTH: "none",
      AXL_UI_GALLERY: "1",
    },
  },
});
