// An agent row's words (Home): who, when seen, and the wrapping detail phrases under its task.
import type { components } from "@/api/schema";
import { ago } from "./format";

export type Agent = components["schemas"]["AgentView"];

export interface AgentWords {
  /** `harness@host`, as the classic pages name an agent. */
  who: string;
  /** `seen 2m ago`. */
  seen: string;
  /** Each a phrase of its own, so the line wraps between them: activity, last wake, skills. */
  details: string[];
}

export function agentWords(a: Agent, now: number = Date.now()): AgentWords {
  const details = [
    a.last_tool
      ? `last activity ${ago(a.last_activity_at, now)} · ${a.last_tool}`
      : `last activity ${ago(a.last_activity_at, now)}`,
  ];
  if (a.woken_at)
    details.push(
      a.woken_task
        ? `woken ${ago(a.woken_at, now)} · ${a.woken_task.title}`
        : `woken ${ago(a.woken_at, now)}`
    );
  if (a.skills.length > 0) details.push(`skills served: ${a.skills.join(", ")}`);
  return { who: `${a.harness}@${a.host}`, seen: `seen ${ago(a.last_seen_at, now)}`, details };
}
