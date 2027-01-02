// The Backlog's reads and writes: the sections, one task's Start, Plan this and rank moves,
// and Start or Plan this on several at once (a preview, then the run).
import { useQuery } from "@tanstack/react-query";
import type { components } from "./schema";
import { api, unwrap } from "./client";
import { queryKeys } from "./queryKeys";
import { useMutationToast } from "./useMutationToast";

export type BacklogRow = components["schemas"]["BacklogRow"];
export type BacklogSection = components["schemas"]["BacklogSection"];
export type BulkAction = "start" | "plan";
export type BulkPreview = components["schemas"]["BulkPreview"];
export type BulkResult = components["schemas"]["BulkResult"];

/** The backlog of `project` (every project: `null`), a section per project. */
export function useBacklog(project: string | null) {
  return useQuery({
    queryKey: queryKeys.backlog(project),
    queryFn: async ({ signal }) =>
      unwrap(
        await api.GET("/v1/operator/backlog", {
          params: { query: project ? { project } : {} },
          signal,
        })
      ),
  });
}

/** What `action` would do to each of `ids`; read only while `enabled` (the dialog is open). */
export function useBulkPreview(action: BulkAction, ids: string[], enabled: boolean) {
  return useQuery({
    queryKey: queryKeys.bulkPreview(action, ids),
    queryFn: async ({ signal }) =>
      unwrap(
        await api.GET("/v1/operator/backlog/bulk", {
          params: { query: { action, ids: ids.join(",") } },
          signal,
        })
      ),
    enabled: enabled && ids.length > 0,
    staleTime: 0,
  });
}

const invalidates = [queryKeys.tasks(), queryKeys.stats()];

/** "3 started, 1 skipped": the counts that are not zero (the action's own always). */
export function bulkSummary(r: BulkResult): string {
  const s = r.summary;
  const parts = [
    r.action === "start"
      ? `${String(s.started)} started`
      : `${String(s.plan_requested)} ${s.plan_requested === 1 ? "plan" : "plans"} requested`,
  ];
  if (s.skipped > 0) parts.push(`${String(s.skipped)} skipped`);
  if (s.failed > 0) parts.push(`${String(s.failed)} failed`);
  return parts.join(", ");
}

/** Start or Plan this on several tasks, each on its own; one request id per confirm. */
export function useBulkApply() {
  return useMutationToast({
    run: async ({ action, ids }: { action: BulkAction; ids: string[] }) =>
      unwrap(
        await api.POST("/v1/operator/backlog/bulk", {
          body: { request_id: crypto.randomUUID(), action, ids },
        })
      ),
    success: bulkSummary,
    failure: "Could not act on the selected tasks",
    invalidates,
  });
}

export function useStartTask() {
  return useMutationToast({
    run: async (id: string) =>
      unwrap(
        await api.POST("/v1/operator/tasks/{id}/start", { params: { path: { id } }, body: {} })
      ),
    success: "Task started",
    failure: "Could not start the task",
    invalidates,
  });
}

export function usePlanThis() {
  return useMutationToast({
    run: async (id: string) =>
      unwrap(
        await api.POST("/v1/operator/tasks/{id}/plan-this", { params: { path: { id } }, body: {} })
      ),
    success: "Plan requested",
    failure: "Could not request a plan",
    invalidates,
  });
}

export interface RankChange {
  id: string;
  after?: string | null;
  before?: string | null;
  clear?: boolean;
  /** The page's project filter: a backlog task moves within that section. */
  project?: string | null;
}

/** Move up, Move down or Clear rank. */
export function useRank() {
  return useMutationToast({
    run: async ({ id, ...body }: RankChange) =>
      unwrap(
        await api.POST("/v1/operator/tasks/{id}/rank", {
          params: { path: { id } },
          body: {
            after: body.after ?? null,
            before: body.before ?? null,
            clear: body.clear ?? false,
            project: body.project ?? null,
          },
        })
      ),
    success: "Backlog order changed",
    failure: "Could not change the order",
    invalidates: [queryKeys.tasks()],
  });
}
