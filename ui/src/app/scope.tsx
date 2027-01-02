import { useQueryClient } from "@tanstack/react-query";
import { createContext, useContext, useState, type ReactNode } from "react";
import { csrfToken } from "@/api/client";
import { queryKeys } from "@/api/queryKeys";
import { setScope as remember } from "@/api/shell";
import { toast } from "@/components/ui/toast";

export interface Scope {
  /** The scoped project's id; `null` is All projects. */
  project: string | null;
  choose: (project: string | null) => Promise<void>;
}

/** The remembered scope the server put in the shell (`<meta name="axl-scope">`). */
export function initialScope(doc: Document = document): string | null {
  const v = doc.querySelector<HTMLMetaElement>('meta[name="axl-scope"]')?.content ?? "";
  return v === "" ? null : v;
}

const ScopeContext = createContext<Scope>({ project: null, choose: () => Promise.resolve() });

export function useScope(): Scope {
  return useContext(ScopeContext);
}

/**
 * The project scope: one choice for every page, kept in the classic pages' cookie (through
 * `POST /ui/scope`) so both UIs follow it. The preview (no server shell) keeps it in memory.
 */
export function ScopeProvider({ children }: { children: ReactNode }) {
  const client = useQueryClient();
  const [project, setProject] = useState(initialScope);
  const choose = async (next: string | null) => {
    try {
      if (csrfToken() !== null) await remember(next);
    } catch (e) {
      toast("error", "Could not switch the scope", e instanceof Error ? e.message : undefined);
      return;
    }
    setProject(next);
    // A `?project=` the page opened with would bring the old scope back on reload.
    const url = new URL(window.location.href);
    if (url.searchParams.has("project")) {
      if (next === null) url.searchParams.delete("project");
      else url.searchParams.set("project", next);
      window.history.replaceState(window.history.state, "", url);
    }
    await client.invalidateQueries({ queryKey: queryKeys.all });
  };
  return <ScopeContext.Provider value={{ project, choose }}>{children}</ScopeContext.Provider>;
}
