// The task page's reads and writes, through the operator API.
import { useInfiniteQuery, useQuery } from "@tanstack/react-query";
import { api, unwrap } from "./client";
import { queryKeys } from "./queryKeys";
import type { paths } from "./schema";

/** The task, its plan, thread, links, PRs and pending decisions. */
export function useTask(id: string) {
  return useQuery({
    queryKey: queryKeys.task(id),
    queryFn: async ({ signal }) =>
      unwrap(await api.GET("/v1/operator/tasks/{id}", { params: { path: { id } }, signal })),
  });
}

/** Its history, newest first, a page at a time (`next` is the older page). */
export function useTaskEvents(id: string) {
  return useInfiniteQuery({
    queryKey: [...queryKeys.task(id), "events"],
    initialPageParam: undefined as string | undefined,
    queryFn: async ({ signal, pageParam }) =>
      unwrap(
        await api.GET("/v1/operator/tasks/{id}/events", {
          params: { path: { id }, query: pageParam ? { before: pageParam } : {} },
          signal,
        })
      ),
    getNextPageParam: (last) => last.next ?? undefined,
  });
}

/** Its subtasks. */
export function useChildren(id: string) {
  return useQuery({
    queryKey: [...queryKeys.task(id), "children"],
    queryFn: async ({ signal }) =>
      unwrap(
        await api.GET("/v1/operator/tasks/{id}/children", { params: { path: { id } }, signal })
      ),
  });
}

/** Whether the stack holding its PR can merge, read while it is in review or delivering. */
export function useMergeStatus(id: string, enabled: boolean) {
  return useQuery({
    queryKey: [...queryKeys.task(id), "merge"],
    enabled,
    queryFn: async ({ signal }) =>
      unwrap(await api.GET("/v1/operator/tasks/{id}/merge", { params: { path: { id } }, signal })),
  });
}

/** The live agents and fleet nodes a dispatch or wake can name, read when its modal opens. */
export function useDispatchTargets(id: string, enabled: boolean) {
  return useQuery({
    queryKey: [...queryKeys.task(id), "targets"],
    enabled,
    queryFn: async ({ signal }) =>
      unwrap(
        await api.GET("/v1/operator/tasks/{id}/dispatch-targets", {
          params: { path: { id } },
          signal,
        })
      ),
  });
}

type PostPath = {
  [P in keyof paths]: paths[P] extends { post: unknown } ? P : never;
}[keyof paths] &
  `/v1/operator/tasks/{id}${string}`;

type Post = (
  path: string,
  init: { params: { path: { id: string } }; body?: object }
) => Promise<{ data?: unknown; error?: unknown; response: Response }>;

/**
 * A write on the task: `POST path` with `body`. The path is checked against the API; the
 * body is what the route's schema names.
 * shortcut: bodies are not type-checked per route; give each write its own typed call if one drifts.
 */
export async function taskPost(path: PostPath, id: string, body?: object): Promise<unknown> {
  const post = api.POST as unknown as Post;
  return unwrap(await post(path, { params: { path: { id } }, ...(body ? { body } : {}) }));
}

/** Removes a link between the task and `other`. */
export async function removeRelated(id: string, other: string) {
  return unwrap(
    await api.POST("/v1/operator/tasks/{id}/related/{other}/remove", {
      params: { path: { id, other } },
      body: {},
    })
  );
}

/** A message to an agent (the holder). */
export async function sendMessage(to: string, body: string) {
  return unwrap(
    await api.POST("/v1/operator/messages", {
      body: { to, body, importance: null, reply_to: null, subject: null },
    })
  );
}
