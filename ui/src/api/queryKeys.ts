// Every query key in one place, so the event-to-invalidation map (shell step) and the
// mutations name the same keys.
export const queryKeys = {
  all: ["axle"] as const,
  usage: (days?: number) => [...queryKeys.all, "usage", days ?? null] as const,
};
