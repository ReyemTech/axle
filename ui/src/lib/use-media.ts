import { useSyncExternalStore } from "react";

/** Whether `query` matches now, following changes (false where there is no matchMedia). */
export function useMedia(query: string): boolean {
  return useSyncExternalStore(
    (change) => {
      if (typeof window.matchMedia !== "function") return () => undefined;
      const m = window.matchMedia(query);
      m.addEventListener("change", change);
      return () => m.removeEventListener("change", change);
    },
    () => typeof window.matchMedia === "function" && window.matchMedia(query).matches
  );
}

/** A phone: under 640px of viewport, where the board changes layout. */
export const PHONE = "(max-width: 639.98px)";
