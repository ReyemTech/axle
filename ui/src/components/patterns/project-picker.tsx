import { Combobox, type OptionGroup } from "@/components/ui/combobox";
import type { Option } from "@/components/ui/select";
import { ORG_SEPARATOR, projectLabel } from "@/lib/project";

export interface Project {
  key: string;
  /** The editable display name; shown beside org › repo when it says more. */
  name?: string | null;
  /** When the owner last used it (ISO time), for the recent group. */
  lastUsed?: string | null;
}

/** The recent group holds this many projects. */
export const RECENT = 5;

/** A project as a picker option: `org › repo` (org muted), its display name as the hint. */
export function projectOption(p: Project): Option {
  const l = projectLabel(p.key, p.name);
  return {
    value: p.key,
    label: l.text,
    ...(l.org === null ? {} : { lead: `${l.org}${ORG_SEPARATOR}` }),
    hint: l.name,
    search: l.search,
  };
}

/** The five most recently used projects first, then the rest by label, each listed once. */
export function projectGroups(projects: Project[]): OptionGroup[] {
  const recent = projects
    .filter((p) => p.lastUsed)
    .sort((a, b) => (b.lastUsed ?? "").localeCompare(a.lastUsed ?? ""))
    .slice(0, RECENT);
  const rest = projects
    .filter((p) => !recent.includes(p))
    .map(projectOption)
    .sort((a, b) => a.label.localeCompare(b.label));
  if (recent.length === 0) return [{ label: "All projects", items: rest }];
  const groups = [{ label: "Recent", items: recent.map(projectOption) }];
  if (rest.length > 0) groups.push({ label: "Other projects", items: rest });
  return groups;
}

export interface ProjectPickerProps {
  projects: Project[];
  value: string | null;
  onChange: (key: string | null) => void;
  label?: string;
}

/**
 * Every project selection in the app: searchable by org, repo, display name or key, the five
 * most recent first.
 */
export function ProjectPicker({
  projects,
  value,
  onChange,
  label = "Project",
}: ProjectPickerProps) {
  const current = projects.find((p) => p.key === value);
  return (
    <Combobox
      label={label}
      groups={projectGroups(projects)}
      value={current ? projectOption(current) : null}
      onValueChange={(o) => {
        onChange(o?.value ?? null);
      }}
      placeholder="Search projects"
      empty="No project matches."
    />
  );
}
