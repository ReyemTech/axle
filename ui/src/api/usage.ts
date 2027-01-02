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
