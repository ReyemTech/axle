// The Backlog's rows and the actions a selection allows, apart from the page so they are
// tested without rendering.
import type { BacklogRow, BacklogSection } from "@/api/backlog";
import { shortId } from "@/lib/format";

/** One line of a Backlog table: a row, or an epic's subtask under it. */
export interface Item {
  row: BacklogRow;
  projectId: string;
  /** "3", or "3.1" for the first subtask of the third item. */
  order: string;
  /** For sorting by order: the section's index, then the positions. */
  rank: number[];
  /** The epic above a subtask. */
  parent: BacklogRow | null;
}

/** The parked items and the started or planned ones, each flattened with their subtasks. */
export function flatten(sections: BacklogSection[]): { parked: Item[]; active: Item[] } {
  const parked: Item[] = [];
  const active: Item[] = [];
  sections.forEach((s, si) => {
    const add = (out: Item[], rows: BacklogRow[], numbered: boolean) => {
      rows.forEach((row, i) => {
        const order = numbered ? String(i + 1) : "";
        out.push({ row, projectId: s.project_id, order, rank: [si, i], parent: null });
        row.children.forEach((c, j) => {
          out.push({
            row: c,
            projectId: s.project_id,
            order: numbered ? `${order}.${String(j + 1)}` : "",
            rank: [si, i, j],
            parent: row,
          });
        });
      });
    };
    add(active, s.active, false);
    add(parked, s.rows, true);
  });
  return { parked, active };
}

export function byRank(a: Item, b: Item): number {
  for (let i = 0; i < Math.max(a.rank.length, b.rank.length); i++) {
    const d = (a.rank[i] ?? -1) - (b.rank[i] ?? -1);
    if (d !== 0) return d;
  }
  return 0;
}

const PRIORITY = ["urgent", "high", "normal", "low"];

/** Urgent first. */
export function byPriority(a: Item, b: Item): number {
  return PRIORITY.indexOf(a.row.task.priority) - PRIORITY.indexOf(b.row.task.priority);
}

/** Newest first. */
export function byAge(a: Item, b: Item): number {
  return b.row.task.created_at.localeCompare(a.row.task.created_at);
}

export function byTitle(a: Item, b: Item): number {
  return a.row.task.title.localeCompare(b.row.task.title);
}

/** "High priority" and the like; empty for normal. */
export function priorityWords(priority: string): string {
  return priority === "normal"
    ? ""
    : `${priority[0]?.toUpperCase() ?? ""}${priority.slice(1)} priority`;
}

/** The row's facts in words, as the classic row shows them. */
export function facts(row: BacklogRow): string[] {
  const out: string[] = [];
  if (row.task.status !== "backlog") out.push(`Now ${row.task.status}`);
  const p = priorityWords(row.task.priority);
  if (p) out.push(p);
  if (row.parked_by_axle) out.push("Parked by Axle: keeps being released");
  for (const b of row.blockers)
    out.push(`Blocked by ${shortId(b.id)}${b.in_backlog ? " · in backlog" : ""}`);
  if (row.docs.length > 0) out.push(`Docs: ${row.docs.join(", ")}`);
  if (row.epic) out.push(`Epic · ${String(row.epic.started)} of ${String(row.epic.total)} started`);
  return out;
}

/** What a single task's Start does, for its confirm; `null`: Start runs at once. */
export function startConsequence(row: BacklogRow): string | null {
  if (row.starts <= 1) return null;
  let s = `Starts ${String(row.starts)} tasks: each subtask without subtasks of its own becomes work agents can claim, as the wake queue places it under the usual caps; a task with subtasks waits as their container.`;
  if (row.gated > 0)
    s += ` ${String(row.gated)} ${row.gated === 1 ? "is" : "are"} blocked by tasks still in the backlog and wait for them.`;
  return s;
}

export type Intent =
  | { kind: "start"; item: Item }
  | { kind: "plan"; item: Item }
  | { kind: "up" | "down" | "clear"; item: Item }
  | { kind: "open"; item: Item }
  | { kind: "bulk"; action: "start" | "plan"; ids: string[] }
  | { kind: "clear-selection" };

export interface Offered {
  label: string;
  intent: Intent;
  primary?: boolean;
}

const plural = (n: number, one: string, many: string) => `${String(n)} ${n === 1 ? one : many}`;

/**
 * The actions valid for the selection (The State-Driven Actions Rule): for one task, only
 * what its state allows, Start first; for several, the bulk Start and Plan this.
 */
export function actionsFor(selected: Item[]): Offered[] {
  const [one] = selected;
  if (selected.length === 0 || !one) return [];
  if (selected.length === 1) {
    const r = one.row;
    const out: Offered[] = [];
    if (r.starts > 0)
      out.push({
        label: r.starts > 1 ? `Start ${String(r.starts)} tasks…` : "Start",
        intent: { kind: "start", item: one },
        primary: true,
      });
    if (r.can_plan) out.push({ label: "Plan this", intent: { kind: "plan", item: one } });
    if (r.up) out.push({ label: "Move up", intent: { kind: "up", item: one } });
    if (r.down) out.push({ label: "Move down", intent: { kind: "down", item: one } });
    if (r.ranked) out.push({ label: "Clear rank", intent: { kind: "clear", item: one } });
    out.push({ label: "Open the task", intent: { kind: "open", item: one } });
    if (out[0] && !out.some((o) => o.primary)) out[0].primary = true;
    return out;
  }
  const ids = selected.map((i) => i.row.task.id);
  const n = selected.length;
  return [
    {
      label: `Start ${plural(n, "task", "tasks")}…`,
      intent: { kind: "bulk", action: "start", ids },
      primary: true,
    },
    {
      label: `Request ${plural(n, "plan", "plans")}…`,
      intent: { kind: "bulk", action: "plan", ids },
    },
    { label: "Clear selection", intent: { kind: "clear-selection" } },
  ];
}

/** The ticked ids still on the page (a live refresh may have started some elsewhere). */
export function stillShown(selected: ReadonlySet<string>, items: Item[]): Item[] {
  return items.filter((i) => selected.has(i.row.task.id));
}

const REASONS: Record<string, string> = {
  not_found: "No such task",
  not_in_backlog: "Not in the backlog",
  plan_approved: "Plan already approved",
  nothing_to_start: "Nothing to start under a task being planned only",
  changed: "It changed meanwhile",
};

/** A skip reason in words. */
export function reasonWords(reason: string | null | undefined): string {
  return REASONS[reason ?? ""] ?? "Skipped";
}

/** What a bulk Start will do to one eligible task, in words ("Starts 3 tasks, subtasks included"). */
export function previewNote(t: {
  starts?: number | null;
  gated?: number | null;
  plan_first?: boolean | null;
}): string {
  const notes: string[] = [];
  if ((t.starts ?? 0) > 1)
    notes.push(`Starts ${plural(t.starts ?? 0, "task", "tasks")}, subtasks included`);
  if ((t.gated ?? 0) > 0)
    notes.push(`${plural(t.gated ?? 0, "is", "are")} blocked by tasks still in the backlog`);
  if (t.plan_first) notes.push("It requires a plan: an agent plans it first");
  return notes.join(" · ");
}

export const WAKE_WORDS = {
  start:
    "Started tasks become work agents can claim. Nobody is woken directly: the wake queue places each on the next idle session, under the usual caps.",
  plan: "Each becomes plan-only work: Axle wakes an agent to write its plan, under the usual wake caps, and approving the plan returns the task to the backlog.",
} as const;
