import { useState } from "react";
import { useTaskSearch } from "@/api/shell";
import { useScope } from "@/app/scope";
import type { OptionGroup } from "@/components/ui/combobox";
import { CommandDialog } from "@/components/ui/command";
import type { Option } from "@/components/ui/select";
import { matchesQuery } from "@/lib/project";
import { NAV } from "./nav";
import { ALL_PROJECTS, scopeOptions, type ScopeProject } from "./scope-picker";

export interface PaletteTask {
  id: string;
  title: string;
  status: string;
}

/** A task's short id (`axl-` and the last 8 hex digits), as agents and the classic UI name it. */
export function shortId(id: string): string {
  return `axl-${id.replace(/-/g, "").slice(-8).toLowerCase()}`;
}

const SHORT_ID = /^(?:axl-)?([0-9a-f]{8})$/i;

/**
 * What the palette lists for `query`: the pages it names, the scopes to switch to (once
 * something is typed), a short id's jump and the tasks whose title matches.
 */
export function paletteGroups(
  query: string,
  projects: ScopeProject[],
  tasks: PaletteTask[]
): OptionGroup[] {
  const q = query.trim();
  const pages = NAV.filter((l) => q === "" || matchesQuery(l.label, q)).map<Option>((l) => ({
    value: `page:${l.href}`,
    label: l.label,
    hint: l.key ? `g ${l.key}` : null,
  }));
  const scopes =
    q === ""
      ? []
      : scopeOptions(projects)
          .filter((o) => matchesQuery(o.search ?? o.label, q))
          .slice(0, 6)
          .map((o) => ({
            ...o,
            value: `scope:${o.value}`,
            hint: o.value === ALL_PROJECTS ? "Switch scope" : (o.hint ?? "Switch scope"),
          }));
  const id = SHORT_ID.exec(q)?.[1]?.toLowerCase();
  const found: Option[] = id ? [{ value: `search:axl-${id}`, label: `Find task axl-${id}` }] : [];
  for (const t of tasks) {
    found.push({ value: `task:${t.id}`, label: t.title, hint: `${shortId(t.id)} · ${t.status}` });
  }
  return [
    { label: "Pages", items: pages },
    { label: "Project scope", items: scopes },
    { label: "Tasks", items: found },
  ];
}

/** Where a palette choice leads: an address, or a scope to switch to. */
export function paletteTarget(value: string): { href: string } | { scope: string | null } {
  const at = value.indexOf(":");
  const kind = value.slice(0, at);
  const rest = value.slice(at + 1);
  if (kind === "page") return { href: rest };
  if (kind === "scope") return { scope: rest === ALL_PROJECTS ? null : rest };
  if (kind === "task") return { href: `/ui/tasks/${rest}` };
  return { href: `/ui/search?q=${encodeURIComponent(rest)}` };
}

/**
 * `⌘K`, **Search or jump**: pages, the project scope, and tasks by title or short id (in
 * the current scope).
 */
export function Palette({
  open,
  onOpenChange,
  projects,
  go,
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  projects: ScopeProject[];
  go: (href: string) => void;
}) {
  const [query, setQuery] = useState("");
  const scope = useScope();
  const search = useTaskSearch(query, scope.project);
  const tasks = query.trim().length >= 2 ? (search.data?.tasks ?? []) : [];
  const close = (o: boolean) => {
    if (!o) setQuery("");
    onOpenChange(o);
  };
  return (
    <CommandDialog
      open={open}
      onOpenChange={close}
      title="Search or jump"
      label="Search pages, projects and tasks, or type a task id"
      placeholder="Pages, projects, tasks, or a task id axl-…"
      groups={paletteGroups(query, projects, tasks)}
      query={query}
      onQueryChange={setQuery}
      empty="Nothing matches. Try fewer words."
      help={
        search.isFetching
          ? "Searching tasks…"
          : search.isError
            ? `Tasks could not be searched: ${search.error.message}`
            : "Arrow keys move, Enter opens, Esc closes."
      }
      onSelect={(o) => {
        const to = paletteTarget(o.value);
        close(false);
        if ("href" in to) go(to.href);
        else void scope.choose(to.scope);
      }}
    />
  );
}
