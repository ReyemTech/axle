import type { components } from "@/api/schema";

type Spec = components["schemas"]["Spec"];
const FIELDS = ["given", "when", "then"] as const;

/** One spec a pending change touches, as the classic card words it (`service::specs::diff`). */
export interface SpecLine {
  name: string;
  kind: "run" | "text" | "added" | "removed";
  oldRun: string;
  newRun: string;
  /** Each changed Given/When/Then (every field of an added spec, `before` blank). */
  wording: { field: string; before: string; after: string }[];
}

/** What the proposed specs change against the approved ones, in the proposed order, then removals. */
export function specDiff(current: Spec[], proposed: Spec[]): SpecLine[] {
  const was = new Map(current.map((s) => [s.name, s]));
  const lines: SpecLine[] = [];
  for (const p of proposed) {
    const c = was.get(p.name);
    if (!c) {
      lines.push({
        name: p.name,
        kind: "added",
        oldRun: "",
        newRun: p.run,
        wording: FIELDS.map((f) => ({ field: f, before: "", after: p[f] })),
      });
      continue;
    }
    const wording = FIELDS.filter((f) => c[f] !== p[f]).map((f) => ({
      field: f,
      before: c[f],
      after: p[f],
    }));
    if (c.run !== p.run)
      lines.push({ name: p.name, kind: "run", oldRun: c.run, newRun: p.run, wording });
    else if (wording.length > 0)
      lines.push({ name: p.name, kind: "text", oldRun: c.run, newRun: p.run, wording });
  }
  const kept = new Set(proposed.map((s) => s.name));
  for (const c of current)
    if (!kept.has(c.name))
      lines.push({ name: c.name, kind: "removed", oldRun: c.run, newRun: "", wording: [] });
  return lines;
}

/** The line's sentence, as the classic card writes it. */
export function specLineWords(l: SpecLine): string {
  switch (l.kind) {
    case "run":
      return `Changes ${l.name}: its check command goes from ${l.oldRun} to ${l.newRun}`;
    case "text":
      return `Changes the wording of ${l.name}; its check command stays ${l.newRun}`;
    case "added":
      return `Adds ${l.name}, checked by ${l.newRun}`;
    case "removed":
      return `Removes ${l.name}, which was checked by ${l.oldRun}`;
  }
}
