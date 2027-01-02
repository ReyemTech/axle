// Every query key in one place, so the event-to-invalidation map (src/app/events.ts) and the
// mutations name the same keys.
export const queryKeys = {
  all: ["axle"] as const,
  usage: (days?: number) => [...queryKeys.all, "usage", days ?? null] as const,
  usageBreakdown: (days: number, group: string) =>
    [...queryKeys.all, "usage", "breakdown", days, group] as const,
  projects: () => [...queryKeys.all, "projects"] as const,
  me: () => [...queryKeys.all, "me"] as const,
  stats: () => [...queryKeys.all, "stats"] as const,
  needs: () => [...queryKeys.all, "needs"] as const,
  /** Every task list (filters follow as more parts). */
  tasks: () => [...queryKeys.all, "tasks"] as const,
  taskSearch: (title: string, project: string | null) =>
    [...queryKeys.tasks(), "search", title, project] as const,
  /** Every open task page (its detail holds the thread). */
  taskDetails: () => [...queryKeys.all, "task"] as const,
  task: (id: string) => [...queryKeys.taskDetails(), id] as const,
  /** A task's thread; without an id, every thread. */
  thread: (id?: string) =>
    id === undefined
      ? ([...queryKeys.all, "thread"] as const)
      : ([...queryKeys.all, "thread", id] as const),
  board: () => [...queryKeys.all, "board"] as const,
  inbox: () => [...queryKeys.all, "inbox"] as const,
  chats: () => [...queryKeys.all, "chats"] as const,
  /** Chat's agent list (under `chats`, so `message.created` re-reads it). */
  chatAgents: () => [...queryKeys.chats(), "agents"] as const,
  /** One agent's conversation, every page loaded (under `chats`). */
  conversation: (agent: string) => [...queryKeys.chats(), "conversation", agent] as const,
  settings: () => [...queryKeys.all, "settings"] as const,
  autonomy: () => [...queryKeys.all, "autonomy"] as const,
  engineHealth: () => [...queryKeys.all, "engine", "health"] as const,
  /** Agents seen lately (Home); without a project, every scope's read. */
  agents: (project?: string | null) =>
    project === undefined
      ? ([...queryKeys.all, "agents"] as const)
      : ([...queryKeys.all, "agents", project] as const),
  /** Tasks finished lately (Home); without a project, every scope's read. */
  recent: (project?: string | null) =>
    project === undefined
      ? ([...queryKeys.all, "recent"] as const)
      : ([...queryKeys.all, "recent", project] as const),
};
