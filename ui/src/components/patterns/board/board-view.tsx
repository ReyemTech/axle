import { useRef, useState, type ReactNode } from "react";
import type { BoardCard, BoardColumn } from "@/api/board";
import { Button } from "@/components/ui/button";
import { Collapsible } from "@/components/ui/collapsible";
import { Tab, Tabs, TabsList } from "@/components/ui/tabs";
import { cardCount, columnKey, countWords, emptyWords } from "@/lib/board";

/** How a view draws one card: the page gives it the card and whether it is a work request. */
export type RenderCard = (card: BoardCard, requested: boolean) => ReactNode;

function Lane({ title, cards }: { title: string; cards: ReactNode[] }) {
  if (cards.length === 0) return null;
  return (
    <section className="flex flex-col gap-xs">
      <h3 className="text-label text-muted uppercase">{title}</h3>
      <ul className="flex flex-col gap-xs">{cards}</ul>
    </section>
  );
}

/**
 * A column's cards: Open's Requested lane above and Gated lane below, the rest capped at `cap`
 * with **Show N more** (no reload), and a sentence when it is empty.
 */
export function ColumnBody({
  column,
  cap,
  render,
}: {
  column: BoardColumn;
  cap: number;
  render: RenderCard;
}) {
  const [all, setAll] = useState(false);
  const shown = all ? column.cards : column.cards.slice(0, cap);
  const li = (c: BoardCard, requested = false) => <li key={c.task.id}>{render(c, requested)}</li>;
  if (cardCount(column) === 0) return <p className="text-meta text-muted">{emptyWords(column)}</p>;
  return (
    <div className="flex flex-col gap-sm">
      <Lane title="Requested" cards={column.requested.map((c) => li(c, true))} />
      {shown.length > 0 ? (
        <ul className="flex flex-col gap-xs">{shown.map((c) => li(c))}</ul>
      ) : null}
      {column.cards.length > shown.length ? (
        <Button size="sm" onClick={() => setAll(true)}>
          {`Show ${column.cards.length - shown.length} more`}
        </Button>
      ) : null}
      <Lane title="Blocked by other tasks" cards={column.gated.map((c) => li(c))} />
    </div>
  );
}

function Head({ column, id }: { column: BoardColumn; id: string }) {
  return (
    <h2 id={id} className="flex items-baseline justify-between gap-sm border-b-2 border-ink pb-xs">
      <span className="text-label font-semibold uppercase">{column.label}</span>
      <span className="text-meta text-muted">{countWords(column)}</span>
    </h2>
  );
}

/** Desktop: the columns side by side, scrolling sideways when they do not fit. */
export function BoardColumns({
  columns,
  cap,
  render,
}: {
  columns: BoardColumn[];
  cap: number;
  render: RenderCard;
}) {
  return (
    <div className="flex gap-sm overflow-x-auto pb-sm">
      {columns.map((c) => {
        const id = `column-${columnKey(c)}`;
        return (
          <section
            key={columnKey(c)}
            aria-labelledby={id}
            className="flex min-h-40 w-60 min-w-60 flex-1 flex-col gap-sm rounded-lg bg-band p-sm"
          >
            <Head column={c} id={id} />
            <ColumnBody column={c} cap={cap} render={render} />
          </section>
        );
      })}
    </div>
  );
}

/** Phone (b): one collapsible group per column, in board order; Done and empty ones closed. */
export function BoardPhoneList({
  columns,
  cap,
  render,
}: {
  columns: BoardColumn[];
  cap: number;
  render: RenderCard;
}) {
  return (
    <div className="flex flex-col gap-md">
      {columns.map((c) => (
        <section key={columnKey(c)} className="rounded-lg bg-band p-sm">
          <Collapsible
            label={`${c.label} · ${countWords(c)}`}
            defaultOpen={cardCount(c) > 0 && c.status !== "done"}
          >
            <ColumnBody column={c} cap={cap} render={render} />
          </Collapsible>
        </section>
      ))}
    </div>
  );
}

/**
 * Phone (a): one column at a time. The switcher names every column with its count; a swipe
 * snaps to the next column and the switcher follows, a tap on it scrolls there.
 */
export function BoardPhoneColumns({
  columns,
  cap,
  render,
}: {
  columns: BoardColumn[];
  cap: number;
  render: RenderCard;
}) {
  const [active, setActive] = useState(0);
  const strip = useRef<HTMLDivElement>(null);
  const show = (i: number) => {
    setActive(i);
    const el = strip.current;
    if (el) el.scrollLeft = i * el.clientWidth;
  };
  return (
    <div className="flex flex-col gap-sm">
      <Tabs value={active} onValueChange={(v: number) => show(v)}>
        <TabsList aria-label="Board columns" className="overflow-x-auto">
          {columns.map((c, i) => (
            <Tab key={columnKey(c)} value={i} className="whitespace-nowrap">
              {`${c.label} ${c.done ? countWords(c) : cardCount(c)}`}
            </Tab>
          ))}
        </TabsList>
      </Tabs>
      <div
        ref={strip}
        onScroll={(e) => {
          const el = e.currentTarget;
          if (el.clientWidth > 0) setActive(Math.round(el.scrollLeft / el.clientWidth));
        }}
        className="flex snap-x snap-mandatory overflow-x-auto scroll-smooth motion-reduce:scroll-auto"
      >
        {columns.map((c, i) => (
          <section
            key={columnKey(c)}
            aria-label={`${c.label}, ${countWords(c)}`}
            {...(i === active ? {} : { inert: true })}
            className="w-full shrink-0 snap-start px-xs"
          >
            <div className="rounded-lg bg-band p-sm">
              <ColumnBody column={c} cap={cap} render={render} />
            </div>
          </section>
        ))}
      </div>
    </div>
  );
}
