import { useQuery } from "@tanstack/react-query";
import { api, unwrap } from "./client";
import { queryKeys } from "./queryKeys";

/** Token use and cost, in total and by project, over the last `days` (the server's default). */
export function useUsage(days?: number) {
  return useQuery({
    queryKey: queryKeys.usage(days),
    queryFn: async ({ signal }) =>
      unwrap(
        await api.GET("/v1/operator/usage", {
          params: { query: days === undefined ? {} : { days } },
          signal,
        })
      ),
  });
}

/** What a breakdown groups by: one row per UTC day, or per value of a dimension. */
export type UsageGroup = "day" | "project" | "model" | "harness" | "host";

/** Token use and cost over the last `days`, one row per `group` value. */
export function useUsageBreakdown(days: number, group: UsageGroup) {
  return useQuery({
    queryKey: queryKeys.usageBreakdown(days, group),
    queryFn: async ({ signal }) =>
      unwrap(
        await api.GET("/v1/operator/usage/breakdown", {
          params: { query: { days, group } },
          signal,
        })
      ),
  });
}

/** Every project, for naming a project id. */
export function useProjects() {
  return useQuery({
    queryKey: queryKeys.projects(),
    queryFn: async ({ signal }) => unwrap(await api.GET("/v1/operator/projects", { signal })),
  });
}
