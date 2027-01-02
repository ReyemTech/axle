// The shell's reads and writes: who is signed in, the top bar's counts, the palette's task
// search, and the display and scope switches.
import { keepPreviousData, useQuery } from "@tanstack/react-query";
import { api, classicRequest, csrfToken, unwrap } from "./client";
import { queryKeys } from "./queryKeys";
import { useMutationToast } from "./useMutationToast";

/** Who this session is: a 401 means not signed in (or the preview has no token). */
export function useMe() {
  return useQuery({
    queryKey: queryKeys.me(),
    queryFn: async ({ signal }) => unwrap(await api.GET("/v1/operator/me", { signal })),
  });
}

/** How often Needs you is re-read while the tab is visible (see `useNeeds`). */
export const NEEDS_REFRESH_MS = 60_000;

/** Tasks by status and unread mail, for the counters; re-read when the tab regains focus. */
export function useStats(enabled = true) {
  return useQuery({
    queryKey: queryKeys.stats(),
    queryFn: async ({ signal }) => unwrap(await api.GET("/v1/operator/stats", { signal })),
    enabled,
    refetchOnWindowFocus: true,
  });
}

/**
 * The Needs you cards; the top bar counts them. Some changes follow only the clock (a snooze
 * running out) and send no event, and the API gives no snooze end to wait for, so it is
 * re-read every minute while the tab is visible, and when the tab regains focus.
 */
export function useNeeds(enabled = true) {
  return useQuery({
    queryKey: queryKeys.needs(),
    queryFn: async ({ signal }) => unwrap(await api.GET("/v1/operator/needs", { signal })),
    enabled,
    refetchInterval: NEEDS_REFRESH_MS,
    refetchIntervalInBackground: false,
    refetchOnWindowFocus: true,
  });
}

/** Tasks whose title holds `title` (in `project`, or every project), for the palette. */
export function useTaskSearch(title: string, project: string | null) {
  const q = title.trim();
  return useQuery({
    queryKey: queryKeys.taskSearch(q, project),
    queryFn: async ({ signal }) =>
      unwrap(
        await api.GET("/v1/operator/tasks", {
          params: { query: { title: q, limit: 8, ...(project ? { project } : {}) } },
          signal,
        })
      ),
    enabled: q.length >= 2,
    placeholderData: keepPreviousData,
  });
}

export type Theme = "system" | "light" | "dark";
export type Density = "comfortable" | "compact";

/** Sets the owner's `ui.theme`, as the Settings page does. */
export function useSetTheme() {
  return useMutationToast({
    run: async (theme: Theme) =>
      unwrap(
        await api.POST("/v1/operator/settings/set", {
          body: { key: "ui.theme", value: theme, project: null },
        })
      ),
    success: "Theme saved",
    failure: "Could not save the theme",
    invalidates: [queryKeys.settings()],
  });
}

/** Stores this browser's card density in its cookie, as the Board's switch does. */
export function setDensity(density: Density): Promise<void> {
  return classicRequest(`/ui/board/density?set=${density === "compact" ? "compact" : "detailed"}`);
}

/** Remembers the project scope (`null`: All projects) in the classic pages' cookie. */
export function setScope(project: string | null): Promise<void> {
  return classicRequest("/ui/scope", { project: project ?? "" });
}

/** Whether the server offers Log out (it has a sign-in: `<meta name="axl-logout">`). */
export function canLogOut(doc: Document = document): boolean {
  return doc.querySelector('meta[name="axl-logout"]') !== null;
}

/** Logs out as the classic bar does: a signed form POST, then the server's login page. */
export function logOut(doc: Document = document): void {
  const form = doc.createElement("form");
  form.method = "post";
  form.action = "/ui/logout";
  const field = doc.createElement("input");
  field.type = "hidden";
  field.name = "csrf";
  field.value = csrfToken(doc) ?? "";
  form.append(field);
  doc.body.append(form);
  form.submit();
}
