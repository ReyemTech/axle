import { useState } from "react";
import { useScope } from "@/app/scope";
import { Button } from "@/components/ui/button";
import type { OptionGroup } from "@/components/ui/combobox";
import { CommandDialog } from "@/components/ui/command";
import type { Option } from "@/components/ui/select";
import { matchesQuery, projectLabel } from "@/lib/project";
import { cn } from "@/lib/utils";
import { projectGroups } from "../project-picker";

export interface ScopeProject {
  id: string;
  key: string;
  display_name?: string | null;
  hidden?: boolean;
}

/** The value of the All projects option (the classic form's empty `project`). */
export const ALL_PROJECTS = "";

/**
 * The ProjectPicker's groups and `org › repo` labels, by project id, after **All projects**.
 * Hidden projects are left out unless one is the current scope.
 */
export function scopeGroups(projects: ScopeProject[], current: string | null): OptionGroup[] {
  const shown = projects.filter((p) => !p.hidden || p.id === current);
  const byKey = new Map(shown.map((p) => [p.key, p.id]));
  const groups = projectGroups(shown.map((p) => ({ key: p.key, name: p.display_name ?? null })));
  return [
    { label: "Scope", items: [{ value: ALL_PROJECTS, label: "All projects" }] },
    ...groups.map((g) => ({
      label: g.label === "All projects" ? "Projects" : g.label,
      items: g.items.map((o) => ({ ...o, value: byKey.get(o.value) ?? o.value })),
    })),
  ];
}

/** Every scope option in one list. */
export function scopeOptions(projects: ScopeProject[]): Option[] {
  return scopeGroups(projects, null).flatMap((g) => g.items);
}

/** The scope's words: `org › repo` (the org muted), or All projects. */
export function ScopeName({
  project,
  muted = "text-bar-muted",
}: {
  project: ScopeProject | undefined;
  muted?: string;
}) {
  if (!project) return <strong className="font-semibold">All projects</strong>;
  const l = projectLabel(project.key, project.display_name);
  return (
    <span className="truncate">
      {/* The space outside the span stays in the accessible name. */}
      {l.org === null ? null : (
        <>
          <span className={muted}>{l.org} ›</span>{" "}
        </>
      )}
      <strong className="font-semibold">{l.repo}</strong>
    </span>
  );
}

/**
 * The top bar's project scope: a button naming it that opens the project list in a dialog
 * (full screen on a phone). Choosing switches at once, for every page.
 */
export function ScopePicker({
  projects,
  tone = "bar",
  className,
}: {
  projects: ScopeProject[];
  /** `bar` on the navy top bar, `page` on a page or sheet surface. */
  tone?: "bar" | "page";
  className?: string;
}) {
  const muted = tone === "bar" ? "text-bar-muted" : "text-muted";
  const scope = useScope();
  const [open, setOpen] = useState(false);
  const [query, setQuery] = useState("");
  const current = projects.find((p) => p.id === scope.project);
  const groups = scopeGroups(projects, scope.project).map((g) => ({
    ...g,
    items: g.items.filter((o) => matchesQuery(o.search ?? o.label, query)),
  }));
  const close = (o: boolean) => {
    if (!o) setQuery("");
    setOpen(o);
  };
  return (
    <>
      <Button
        variant={tone === "bar" ? "ghost" : "secondary"}
        onClick={() => setOpen(true)}
        aria-haspopup="dialog"
        className={cn(
          "min-w-0 justify-start",
          tone === "bar" && "text-bar-text hover:not-data-disabled:bg-bar-field",
          className
        )}
      >
        <span className={muted}>Scope:</span> <ScopeName project={current} muted={muted} />
      </Button>
      <CommandDialog
        open={open}
        onOpenChange={close}
        title="Project scope"
        label="Search projects by org, repository or name"
        placeholder="Search projects"
        groups={groups}
        query={query}
        onQueryChange={setQuery}
        empty="No project matches."
        help="Pages show the project you choose; counts stay for every project."
        onSelect={(o) => {
          close(false);
          void scope.choose(o.value === ALL_PROJECTS ? null : o.value);
        }}
      />
    </>
  );
}
