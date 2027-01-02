// The Backlog's reads and writes: the sections, one task's Start, Plan this and rank moves,
// and Start or Plan this on several at once (a preview, then the run).
import { useQuery } from "@tanstack/react-query";
import type { components } from "./schema";
import { ApiError, api, unwrap } from "./client";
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

/** At most this many ids per `backlog/bulk` call (the server's `BULK_MAX`). */
export const BULK_MAX = 50;

/** `ids` in calls of at most `BULK_MAX`, in order. */
export function batches(ids: string[], size: number = BULK_MAX): string[][] {
  const out: string[][] = [];
  for (let i = 0; i < ids.length; i += size) out.push(ids.slice(i, i + size));
  return out;
}

/**
 * What `action` would do to each of `ids`, one preview per batch of `BULK_MAX`, merged;
 * read only while `enabled` (the dialog is open).
 */
export function useBulkPreview(action: BulkAction, ids: string[], enabled: boolean) {
  return useQuery({
    queryKey: queryKeys.bulkPreview(action, ids),
    queryFn: async ({ signal }) => {
      const merged: BulkPreview = { action, tasks: [], eligible: 0, skipped: 0 };
      for (const batch of batches(ids)) {
        const p = unwrap(
          await api.GET("/v1/operator/backlog/bulk", {
            params: { query: { action, ids: batch.join(",") } },
            signal,
          })
        );
        merged.tasks.push(...p.tasks);
        merged.eligible += p.eligible;
        merged.skipped += p.skipped;
      }
      return merged;
    },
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

/**
 * Runs `action` on `ids` in batches of `BULK_MAX`, one after another, each with its own
 * request id, and answers one combined result. A batch that fails stops the rest; the error
 * then says what the earlier batches did.
 */
export async function runBulk(action: BulkAction, ids: string[]): Promise<BulkResult> {
  const all: BulkResult = {
    request_id: "",
    action,
    outcomes: [],
    summary: { started: 0, plan_requested: 0, skipped: 0, failed: 0 },
  };
  let done = 0;
  for (const batch of batches(ids)) {
    let r: BulkResult;
    try {
      r = unwrap(
        await api.POST("/v1/operator/backlog/bulk", {
          body: { request_id: crypto.randomUUID(), action, ids: batch },
        })
      );
    } catch (e) {
      if (done === 0 || !(e instanceof ApiError)) throw e;
      throw new ApiError(e.status, `${bulkSummary(all)} before it stopped: ${e.message}`);
    }
    done += 1;
    all.request_id = r.request_id;
    all.outcomes.push(...r.outcomes);
    all.summary.started += r.summary.started;
    all.summary.plan_requested += r.summary.plan_requested;
    all.summary.skipped += r.summary.skipped;
    all.summary.failed += r.summary.failed;
  }
  return all;
}

/** Start or Plan this on several tasks, each on its own, in batches the server accepts. */
export function useBulkApply() {
  return useMutationToast({
    run: ({ action, ids }: { action: BulkAction; ids: string[] }) => runBulk(action, ids),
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
