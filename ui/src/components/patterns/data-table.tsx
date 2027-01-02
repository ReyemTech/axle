import { useRef, useState, type ReactNode } from "react";
import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import { Input } from "@/components/ui/input";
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
import { FormField } from "./form-field";

export interface Column<Row> {
  key: string;
  header: string;
  cell: (row: Row) => ReactNode;
  /** Numbers align right. */
  numeric?: boolean;
  /** Makes the column sortable: the ascending order. */
  sort?: (a: Row, b: Row) => number;
}

/** Rows the owner ticks to act on (the page's head or selection bar holds the actions). */
export interface Selection<Row> {
  selected: ReadonlySet<string>;
  onChange: (next: Set<string>) => void;
  /** The checkbox's name, in words ("Select: Fix the login"). */
  label: (row: Row) => string;
  /** Rows without a checkbox (nothing to do to them); all by default. */
  canSelect?: (row: Row) => boolean;
  /**
   * The cards' Select mode (a phone): checkboxes show on the cards only while it is on; a
   * **Select** button over the cards, or a long press on a card (which also ticks it), turns
   * it on. Absent: always on.
   */
  mode?: boolean;
  onMode?: (on: boolean) => void;
}

export interface DataTableProps<Row> {
  columns: Column<Row>[];
  rows: Row[];
  rowKey: (row: Row) => string;
  /** What the table says with no rows. */
  empty: string;
  caption?: string;
  loading?: boolean;
  /** The column sorted first, and which way; absent: the rows' own order. */
  initialSort?: { key: string; desc?: boolean };
  /** A Filter field over the table: the words a row matches on. */
  filter?: (row: Row) => string;
  selection?: Selection<Row>;
}

type Sort = { key: string; desc: boolean } | null;

const LONG_PRESS_MS = 500;

/**
 * A dense table of rows; loading and empty states are spelled out, never a blank box. Where
 * it has less than 640px (a phone, a narrow panel: a container query, not the viewport) the
 * rows reflow into cards: the first column is the card's title, the rest label and value.
 * Optional: sortable columns (their headers are buttons), a Filter field, and selection.
 */
export function DataTable<Row>({
  columns,
  rows,
  rowKey,
  empty,
  caption,
  loading = false,
  initialSort,
  filter,
  selection,
}: DataTableProps<Row>) {
  const [sort, setSort] = useState<Sort>(
    initialSort ? { key: initialSort.key, desc: initialSort.desc ?? false } : null
  );
  const [query, setQuery] = useState("");
  const press = useRef<ReturnType<typeof setTimeout> | null>(null);
  if (loading)
    return (
      <p className="text-body text-muted" role="status">
        Loading…
      </p>
    );
  if (rows.length === 0) return <EmptyState title={empty} />;

  const q = query.trim().toLowerCase();
  const matched = filter && q ? rows.filter((r) => filter(r).toLowerCase().includes(q)) : rows;
  const by = columns.find((c) => c.key === sort?.key)?.sort;
  const shown =
    by && sort ? [...matched].sort((a, b) => (sort.desc ? by(b, a) : by(a, b))) : matched;
  const align = (c: Column<Row>) => (c.numeric ? "text-right tabular-nums" : "");
  const [first, ...rest] = columns;

  const can = (r: Row) => selection?.canSelect?.(r) ?? true;
  const selectable = selection ? shown.filter(can).map(rowKey) : [];
  const ticked = selectable.filter((k) => selection?.selected.has(k)).length;
  const toggle = (key: string, on: boolean) => {
    if (!selection) return;
    const next = new Set(selection.selected);
    if (on) next.add(key);
    else next.delete(key);
    selection.onChange(next);
  };
  const toggleAll = (on: boolean) => {
    if (!selection) return;
    const next = new Set(selection.selected);
    for (const k of selectable) {
      if (on) next.add(k);
      else next.delete(k);
    }
    selection.onChange(next);
  };
  const box = (r: Row) =>
    selection && can(r) ? (
      <Checkbox
        aria-label={selection.label(r)}
        checked={selection.selected.has(rowKey(r))}
        onCheckedChange={(on) => toggle(rowKey(r), on)}
      />
    ) : null;
  const cardBoxes = selection !== undefined && (selection.mode ?? true);
  const cancelPress = () => {
    if (press.current !== null) clearTimeout(press.current);
    press.current = null;
  };
  const startPress = (r: Row) => {
    if (!selection?.onMode || !can(r) || selection.mode) return;
    cancelPress();
    press.current = setTimeout(() => {
      press.current = null;
      selection.onMode?.(true);
      toggle(rowKey(r), true);
    }, LONG_PRESS_MS);
  };

  return (
    <div className="@container flex flex-col gap-sm">
      {filter ? (
        <div className="max-w-80">
          <FormField label="Filter">
            <Input
              type="search"
              value={query}
              placeholder="Title, id or fact"
              onChange={(e) => setQuery(e.target.value)}
            />
          </FormField>
        </div>
      ) : null}
      {shown.length === 0 ? (
        <p className="text-body text-muted" role="status">
          No row matches “{query.trim()}”.
        </p>
      ) : (
        <>
          {selection?.onMode ? (
            <div className="flex @min-[40rem]:hidden">
              <Button onClick={() => selection.onMode?.(!selection.mode)}>
                {selection.mode ? "Done selecting" : "Select"}
              </Button>
            </div>
          ) : null}
          <ul
            className="flex flex-col gap-sm @min-[40rem]:hidden"
            {...(caption ? { "aria-label": caption } : {})}
          >
            {shown.map((r) => (
              <li
                key={rowKey(r)}
                className={cn(
                  "flex flex-col gap-xs rounded-lg border border-card-border bg-card p-md",
                  selection?.selected.has(rowKey(r)) && "border-ink"
                )}
                onPointerDown={() => startPress(r)}
                onPointerUp={cancelPress}
                onPointerLeave={cancelPress}
                onPointerCancel={cancelPress}
              >
                {first ? (
                  <div className="flex items-start gap-sm text-title">
                    {cardBoxes ? box(r) : null}
                    <div className="min-w-0 flex-1">{first.cell(r)}</div>
                  </div>
                ) : null}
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
                  {selection ? (
                    <TableHead className="w-8">
                      {selectable.length > 0 ? (
                        <Checkbox
                          aria-label="Select all shown"
                          checked={ticked > 0 && ticked === selectable.length}
                          indeterminate={ticked > 0 && ticked < selectable.length}
                          onCheckedChange={toggleAll}
                        />
                      ) : null}
                    </TableHead>
                  ) : null}
                  {columns.map((c) => (
                    <TableHead
                      key={c.key}
                      className={align(c)}
                      {...(c.sort
                        ? {
                            "aria-sort":
                              sort?.key === c.key
                                ? sort.desc
                                  ? ("descending" as const)
                                  : ("ascending" as const)
                                : ("none" as const),
                          }
                        : {})}
                    >
                      {c.sort ? (
                        <Button
                          variant="ghost"
                          size="sm"
                          className="-mx-sm text-label text-muted uppercase"
                          onClick={() =>
                            setSort((s) =>
                              s?.key === c.key
                                ? { key: c.key, desc: !s.desc }
                                : { key: c.key, desc: false }
                            )
                          }
                        >
                          {c.header}
                          <span className="sr-only">
                            {sort?.key === c.key
                              ? sort.desc
                                ? ", sorted descending"
                                : ", sorted ascending"
                              : ", sort"}
                          </span>
                        </Button>
                      ) : (
                        c.header
                      )}
                    </TableHead>
                  ))}
                </TableRow>
              </TableHeader>
              <TableBody>
                {shown.map((r) => (
                  <TableRow key={rowKey(r)}>
                    {selection ? <TableCell className="w-8">{box(r)}</TableCell> : null}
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
        </>
      )}
    </div>
  );
}
