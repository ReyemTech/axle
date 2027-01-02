import type { ReactNode } from "react";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/components/ui/table";
import { cn } from "@/lib/utils";
import { EmptyState } from "./empty-state";

export interface Column<Row> {
  key: string;
  header: string;
  cell: (row: Row) => ReactNode;
  /** Numbers align right. */
  numeric?: boolean;
}

export interface DataTableProps<Row> {
  columns: Column<Row>[];
  rows: Row[];
  rowKey: (row: Row) => string;
  /** What the table says with no rows. */
  empty: string;
  caption?: string;
  loading?: boolean;
}

/**
 * A dense table of rows; loading and empty states are spelled out, never a blank box. Where
 * it has less than 640px (a phone, a narrow panel: a container query, not the viewport) the
 * rows reflow into cards: the first column is the card's title, the rest label and value.
 */
export function DataTable<Row>({
  columns,
  rows,
  rowKey,
  empty,
  caption,
  loading = false,
}: DataTableProps<Row>) {
  if (loading)
    return (
      <p className="text-body text-muted" role="status">
        Loading…
      </p>
    );
  if (rows.length === 0) return <EmptyState title={empty} />;
  const align = (c: Column<Row>) => (c.numeric ? "text-right tabular-nums" : "");
  const [first, ...rest] = columns;
  return (
    <div className="@container">
      <ul
        className="flex flex-col gap-sm @min-[40rem]:hidden"
        {...(caption ? { "aria-label": caption } : {})}
      >
        {rows.map((r) => (
          <li
            key={rowKey(r)}
            className="flex flex-col gap-xs rounded-lg border border-card-border bg-card p-md"
          >
            {first ? <div className="text-title">{first.cell(r)}</div> : null}
            <dl className="grid grid-cols-[auto_1fr] gap-x-md gap-y-xs text-meta">
              {rest.map((c) => (
                <div key={c.key} className="contents">
                  <dt className="text-muted">{c.header}</dt>
                  <dd className={cn("text-body", align(c))}>{c.cell(r)}</dd>
                </div>
              ))}
            </dl>
          </li>
        ))}
      </ul>
      <div className="hidden @min-[40rem]:block">
        <Table>
          {caption ? <caption className="sr-only">{caption}</caption> : null}
          <TableHeader>
            <TableRow>
              {columns.map((c) => (
                <TableHead key={c.key} className={align(c)}>
                  {c.header}
                </TableHead>
              ))}
            </TableRow>
          </TableHeader>
          <TableBody>
            {rows.map((r) => (
              <TableRow key={rowKey(r)}>
                {columns.map((c) => (
                  <TableCell key={c.key} className={align(c)}>
                    {c.cell(r)}
                  </TableCell>
                ))}
              </TableRow>
            ))}
          </TableBody>
        </Table>
      </div>
    </div>
  );
}
