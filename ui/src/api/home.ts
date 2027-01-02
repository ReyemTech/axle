// Home's reads: agents seen lately and tasks finished lately, in the page's scope.
import { useQuery } from "@tanstack/react-query";
import { api, unwrap } from "./client";
import { queryKeys } from "./queryKeys";

/** Presence changes send no event: agents are re-read this often while the tab is visible. */
export const AGENTS_REFRESH_MS = 30_000;
/** A task leaves the two-hour window with no event: Recent is re-read this often. */
export const RECENT_REFRESH_MS = 60_000;

const query = (project: string | null) => (project ? { project } : {});

/** Agents seen in the last 24 hours in `project` (`null`: every project), latest first. */
export function useAgents(project: string | null) {
  return useQuery({
    queryKey: queryKeys.agents(project),
    queryFn: async ({ signal }) =>
      unwrap(await api.GET("/v1/operator/agents", { params: { query: query(project) }, signal })),
    refetchInterval: AGENTS_REFRESH_MS,
    refetchIntervalInBackground: false,
  });
}

/** Tasks done in the last two hours in `project` (`null`: every project), newest first. */
export function useRecent(project: string | null) {
  return useQuery({
    queryKey: queryKeys.recent(project),
    queryFn: async ({ signal }) =>
      unwrap(await api.GET("/v1/operator/recent", { params: { query: query(project) }, signal })),
    refetchInterval: RECENT_REFRESH_MS,
    refetchIntervalInBackground: false,
  });
}
