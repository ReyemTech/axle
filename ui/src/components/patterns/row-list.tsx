import type { ReactNode } from "react";
import { Collapsible } from "@/components/ui/collapsible";

export interface Row {
  key: string;
  content: ReactNode;
}

/**
 * A bordered list of rows (Home's decisions, agents and finished tasks). Each row is a
 * wrapping line of parts, never a grid of fixed columns, so a long part adds a line instead
 * of squeezing its neighbours into a strip.
 */
export function RowList({ label, rows }: { label: string; rows: Row[] }) {
  return (
    <ul
      aria-label={label}
      className="flex flex-col rounded-lg border border-card-border bg-card px-md"
    >
      {rows.map((r) => (
        <li
          key={r.key}
          className="flex min-w-0 flex-wrap items-baseline gap-x-md gap-y-xs border-b border-rule py-sm last:border-b-0"
        >
          {r.content}
        </li>
      ))}
    </ul>
  );
}

/** Rows kept out of sight until asked for, behind a labelled toggle ("Show 3 stale"). */
export function HiddenRows({ label, rows }: { label: string; rows: Row[] }) {
  if (rows.length === 0) return null;
  return (
    <Collapsible label={label}>
      <RowList label={label} rows={rows} />
    </Collapsible>
  );
}
