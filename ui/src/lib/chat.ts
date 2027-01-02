// How Chat words an agent and a message, as the classic page does (src/ui/chat.rs):
// `project · host · harness`, the state in words, and a receipt that says "queued" while the
// agent cannot read at once.
import type { ChatEntry, ChatPeer } from "@/api/chat";
import type { Aspect } from "@/components/patterns/state-label";
import { projectLabel } from "./project";

export interface NamedProject {
  id: string;
  key: string;
  display_name?: string | null;
}

/** `acme › api · mac · claude-code`; the project is left out when it is unknown. */
export function peerName(peer: ChatPeer, projects: NamedProject[]): string {
  const p = projects.find((x) => x.id === peer.project_id);
  const parts = p ? [projectLabel(p.key, p.display_name).text] : [];
  return [...parts, peer.host, peer.harness].join(" · ");
}

const STATES: Record<string, { word: string; aspect: Aspect }> = {
  working: { word: "working", aspect: "red" },
  waiting_on_you: { word: "waiting on you", aspect: "amber" },
  idle: { word: "idle", aspect: "green" },
  offline: { word: "offline", aspect: "neutral" },
};

/** The agent's state as StateLabel draws it; an unknown word is shown as it came. */
export function peerState(state: string): { word: string; aspect: Aspect } {
  return STATES[state] ?? { word: state.replaceAll("_", " ") || "unknown", aspect: "neutral" };
}

/** Your message's receipt in words; not fetched yet from a busy or offline agent: queued. */
export function receiptText(receipt: string, queues: boolean): string {
  return receipt === "sent" && queues ? "queued, delivered at its next step" : receipt;
}

/** The agent's quick replies stay until you write after the question, or it is settled. */
export function openOptions(log: ChatEntry[], index: number): string[] {
  const m = log[index];
  if (m?.direction !== "from_agent" || m.settled) return [];
  return log.slice(index + 1).some((n) => n.direction === "to_agent") ? [] : m.options;
}
