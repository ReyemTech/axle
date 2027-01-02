import type { ReactNode } from "react";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/components/ui/table";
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

/** A dense table of rows; loading and empty states are spelled out, never a blank box. */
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
  return (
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
  );
}
