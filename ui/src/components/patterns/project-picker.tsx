import { Combobox, type OptionGroup } from "@/components/ui/combobox";
import type { Option } from "@/components/ui/select";

export interface Project {
  key: string;
  name: string;
  /** When the owner last used it (ISO time), for the recent group. */
  lastUsed?: string | null;
}

/** The recent group holds this many projects. */
export const RECENT = 5;

/** The five most recently used projects first, then the rest by name, each listed once. */
export function projectGroups(projects: Project[]): OptionGroup[] {
  const toOption = (p: Project): Option => ({ value: p.key, label: p.name });
  const recent = projects
    .filter((p) => p.lastUsed)
    .sort((a, b) => (b.lastUsed ?? "").localeCompare(a.lastUsed ?? ""))
    .slice(0, RECENT);
  const rest = projects
    .filter((p) => !recent.includes(p))
    .sort((a, b) => a.name.localeCompare(b.name));
  if (recent.length === 0) return [{ label: "All projects", items: rest.map(toOption) }];
  const groups = [{ label: "Recent", items: recent.map(toOption) }];
  if (rest.length > 0) groups.push({ label: "Other projects", items: rest.map(toOption) });
  return groups;
}

export interface ProjectPickerProps {
  projects: Project[];
  value: string | null;
  onChange: (key: string | null) => void;
  label?: string;
}

/** Every project selection in the app: searchable, the five most recent first. */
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
      value={current ? { value: current.key, label: current.name } : null}
      onValueChange={(o) => onChange(o?.value ?? null)}
      placeholder="Search projects"
      empty="No project matches."
    />
  );
}
