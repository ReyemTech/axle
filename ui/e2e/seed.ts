import { execFileSync } from "node:child_process";
import { randomUUID } from "node:crypto";
import type { APIRequestContext } from "@playwright/test";

/**
 * Registers an agent session on the e2e server: a token from `axl token create` on the same
 * database (playwright.config.ts), then `POST /v1/register` as the bridge does. Each call
 * makes a new host, so parallel tests never share an agent. Registers `project` (a key) on first use.
 * Returns the agent id and host.
 */
export async function seedAgent(
  request: APIRequestContext,
  host: string,
  project = "github.com/acme/e2e"
) {
  const token = execFileSync(
    process.env.AXL_E2E_BIN ?? "axl",
    ["token", "create", "--label", `e2e-${host}`],
    {
      env: { ...process.env, DATABASE_URL: `sqlite://${process.env.AXL_E2E_DB ?? ""}?mode=rwc` },
      encoding: "utf8",
    }
  ).trim();
  const res = await request.post("/v1/register", {
    headers: { Authorization: `Bearer ${token}` },
    data: {
      session_id: randomUUID(),
      host,
      harness: "claude-code",
      project_key: project,
    },
  });
  if (!res.ok()) throw new Error(`register: ${res.status()} ${await res.text()}`);
  const body = (await res.json()) as { agent_id: string };
  return { id: body.agent_id, host };
}
