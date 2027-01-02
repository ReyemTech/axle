import { describe, expect, it } from "vitest";
import { agentWords, type Agent } from "./agent";

const now = new Date("2027-01-02T12:00:00Z").getTime();
const agent = (extra: Partial<Agent> = {}): Agent => ({
  id: "a1",
  harness: "claude-code",
  host: "mac",
  project_id: null,
  session_id: "s1",
  account: null,
  live: true,
  last_seen_at: "2027-01-02T11:58:00Z",
  last_activity_at: "2027-01-02T11:57:00Z",
  last_tool: null,
  current_task: null,
  woken_at: null,
  woken_task: null,
  skills: [],
  ...extra,
});

describe("agentWords", () => {
  it("names the agent, when it was seen, and its last activity", () => {
    expect(agentWords(agent(), now)).toEqual({
      who: "claude-code@mac",
      seen: "seen 2 min ago",
      details: ["last activity 3 min ago"],
    });
  });

  it("keeps each detail a phrase of its own, so the line wraps between them", () => {
    const w = agentWords(
      agent({
        last_tool: "Bash",
        woken_at: "2027-01-02T11:55:00Z",
        woken_task: { id: "t1", title: "Fix the build" },
        skills: ["review 1a2b from acme/skills@b1c2d3e", "plan 3c4d from acme/skills@b1c2d3e"],
      }),
      now
    );
    expect(w.details).toEqual([
      "last activity 3 min ago · Bash",
      "woken 5 min ago · Fix the build",
      "skills served: review 1a2b from acme/skills@b1c2d3e, plan 3c4d from acme/skills@b1c2d3e",
    ]);
    expect(agentWords(agent({ woken_at: "2027-01-02T11:55:00Z" }), now).details[1]).toBe(
      "woken 5 min ago"
    );
  });
});
