// The Board and the Queue: their reads, a card's moves and the Queue's rank.
import { useQuery, useQueryClient } from "@tanstack/react-query";
import type { components } from "./schema";
import { api, unwrap } from "./client";
import { queryKeys } from "./queryKeys";
import { useMutationToast } from "./useMutationToast";

export type Board = components["schemas"]["Board"];
export type BoardColumn = components["schemas"]["BoardColumn"];
export type BoardCard = components["schemas"]["BoardCard"];
export type Queue = components["schemas"]["Queue"];
export type QueueItem = components["schemas"]["QueueItem"];
export type Position = components["schemas"]["Position"];

/** The board's columns for `project` (null: every project) and `priority` (null: any). */
export function useBoard(project: string | null, priority: string | null) {
  return useQuery({
    queryKey: queryKeys.board(project, priority),
    queryFn: async ({ signal }) =>
      unwrap(
        await api.GET("/v1/operator/board", {
          params: { query: { ...(project ? { project } : {}), ...(priority ? { priority } : {}) } },
          signal,
        })
      ),
  });
}

/**
 * How often the Queue is re-read while the tab is visible: a rank from elsewhere (another tab,
 * an approved reprioritize plan) sends no operator event, so this is the fallback, as the
 * classic Queue's 60 s poll.
 */
export const QUEUE_REFRESH_MS = 60_000;

/** Open tasks by priority, in pick order. */
export function useQueue(project: string | null) {
  return useQuery({
    queryKey: queryKeys.queue(project),
    refetchInterval: QUEUE_REFRESH_MS,
    refetchIntervalInBackground: false,
    queryFn: async ({ signal }) =>
      unwrap(
        await api.GET("/v1/operator/queue", {
          params: { query: project ? { project } : {} },
          signal,
        })
      ),
  });
}

/** Where a card can go: each is one operator action on the task. */
export type Move = "open" | "backlog" | "done" | "advance";

const MOVE_PATH = {
  open: "/v1/operator/tasks/{id}/reopen",
  backlog: "/v1/operator/tasks/{id}/backlog",
  done: "/v1/operator/tasks/{id}/mark-done",
  advance: "/v1/operator/tasks/{id}/advance",
} as const;

/** Moves a board card; the board re-reads either way. */
export function useMoveCard() {
  return useMutationToast({
    // `title` rides along for the toast only.
    run: async (m: { id: string; to: Move; title: string }) =>
      unwrap(
        m.to === "done"
          ? await api.POST(MOVE_PATH.done, { params: { path: { id: m.id } }, body: { note: null } })
          : await api.POST(MOVE_PATH[m.to], { params: { path: { id: m.id } }, body: {} })
      ),
    success: (t) => `Moved "${t.title}": now ${t.status}`,
    failure: "Could not move the task",
    invalidates: [queryKeys.board(), queryKeys.queue(), queryKeys.stats()],
  });
}

export type Rank =
  | { task: string; position: Position }
  | { task: string; after: string | null; before: string | null }
  | { task: string; clear: true };

/** Ranks a Queue task; the toast says where it went ("now 2 of 5 in high priority"). */
export function useRank(project: string | null, reorder: (q: Queue, r: Rank) => Queue) {
  const client = useQueryClient();
  const key = queryKeys.queue(project);
  const m = useMutationToast({
    run: async (r: Rank) =>
      unwrap(
        await api.POST("/v1/operator/queue/rank", {
          body: {
            after: null,
            before: null,
            clear: false,
            project,
            ...r,
          },
        })
      ),
    success: (out) =>
      out.position == null
        ? `"${out.task.title}" is back among the unranked`
        : `"${out.task.title}" is now ${out.position} of ${out.of} in ${out.task.priority} priority`,
    failure: "Could not move the task",
    invalidates: [queryKeys.queue()],
  });
  return {
    ...m,
    /** Shows the move at once (a drop must not snap back), then posts it. */
    rank: (r: Rank) => {
      const now = client.getQueryData<Queue>(key);
      if (now) client.setQueryData(key, reorder(now, r));
      return m.mutateAsync(r);
    },
  };
}
