// The event-to-query map (docs/superpowers/specs/2027-01-02-react-web-ui-design.md, "Live
// updates"): events are hints, ids and states only, so each one names the caches to re-read.
import type { QueryKey } from "@tanstack/react-query";
import { queryKeys } from "@/api/queryKeys";

export interface PublicEvent {
  type: string;
  data?: Record<string, unknown> | null;
}

const str = (v: unknown): string | null => (typeof v === "string" && v !== "" ? v : null);

/** The queries an event makes stale. `reset` (and a reconnect) is everything. */
export function invalidationsFor(event: PublicEvent): QueryKey[] {
  const task = str(event.data?.task);
  const of = (id: string | null) => (id === null ? [] : [queryKeys.task(id)]);
  switch (event.type) {
    case "task.changed":
      return [
        ...of(task),
        queryKeys.tasks(),
        queryKeys.board(),
        queryKeys.needs(),
        queryKeys.stats(),
        // Home: an agent's current task, and what finished.
        queryKeys.agents(),
        queryKeys.recent(),
      ];
    case "message.created":
      // The event names the message, not its task: every open thread re-reads. A message to
      // you can become a Needs you reply card.
      return [
        queryKeys.inbox(),
        queryKeys.chats(),
        queryKeys.thread(),
        queryKeys.taskDetails(),
        queryKeys.stats(),
        queryKeys.needs(),
      ];
    case "request.created":
    case "request.decided":
      return [queryKeys.needs(), ...of(task)];
    case "settings.changed":
      return [queryKeys.settings(), queryKeys.autonomy()];
    case "delivery.health_changed":
      return [queryKeys.needs(), queryKeys.engineHealth()];
    case "reset":
      return [queryKeys.all];
    default:
      // A type this client does not know (axle.event/1 may add some): ignore it.
      return [];
  }
}

/**
 * Collects keys for `wait` ms and hands each on once, so a burst of events costs one
 * refetch per query. A key under another in the batch is dropped (the root covers all).
 */
export function batcher(flush: (keys: QueryKey[]) => void, wait = 250) {
  let pending = new Map<string, QueryKey>();
  let timer: ReturnType<typeof setTimeout> | null = null;
  const run = () => {
    timer = null;
    const keys = [...pending.values()];
    pending = new Map();
    const covered = (k: QueryKey) =>
      keys.some((o) => o !== k && o.length < k.length && o.every((part, i) => part === k[i]));
    flush(keys.filter((k) => !covered(k)));
  };
  return {
    add(keys: QueryKey[]) {
      for (const k of keys) pending.set(JSON.stringify(k), k);
      if (keys.length > 0 && timer === null) timer = setTimeout(run, wait);
    },
    cancel() {
      if (timer !== null) clearTimeout(timer);
      timer = null;
      pending = new Map();
    },
  };
}
