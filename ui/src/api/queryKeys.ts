// Every query key in one place, so the event-to-invalidation map (shell step) and the
// mutations name the same keys.
export const queryKeys = {
  all: ["axle"] as const,
  usage: (days?: number) => [...queryKeys.all, "usage", days ?? null] as const,
  usageBreakdown: (days: number, group: string) =>
    [...queryKeys.all, "usage", "breakdown", days, group] as const,
  projects: () => [...queryKeys.all, "projects"] as const,
};
