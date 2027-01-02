import { cn } from "@/lib/utils";

export interface Counts {
  /** Needs you cards (`needs`). */
  need: number;
  /** Tasks blocked (`stats.tasks.blocked`). */
  blocked: number;
  /** Your unread mail (`stats.unread`). */
  unread: number;
  /** Tasks parked in the backlog (`stats.tasks.backlog`): the Backlog tab's quiet count. */
  backlog: number;
}

/** The counts from the two reads, once both arrived. */
export function counts(
  stats: { tasks: Record<string, number | undefined>; unread: number } | undefined,
  needs: { needs: unknown[] } | undefined
): Counts | null {
  if (!stats || !needs) return null;
  return {
    need: needs.needs.length,
    blocked: stats.tasks.blocked ?? 0,
    unread: stats.unread,
    backlog: stats.tasks.backlog ?? 0,
  };
}

interface Counter {
  n: number;
  word: string;
  href: string;
  /** The glyph when it is not zero: blocked is the square, the rest the amber circle. */
  glyph: "blocked" | "waiting";
}

/** The three counts as words beside their glyphs, each a link; zero is quiet. */
export function Counters({
  value,
  failed = false,
  className,
}: {
  value: Counts | null;
  failed?: boolean;
  className?: string;
}) {
  const box = cn("flex items-center gap-md text-meta", className);
  if (value === null)
    return (
      <p className={cn(box, "text-bar-muted")} role="status">
        {failed ? "Counts unavailable" : "Counting…"}
      </p>
    );
  const items: Counter[] = [
    { n: value.need, word: "need you", href: "/ui/needs", glyph: "waiting" },
    { n: value.blocked, word: "blocked", href: "/ui/board", glyph: "blocked" },
    { n: value.unread, word: "unread", href: "/ui/chat", glyph: "waiting" },
  ];
  return (
    <ul className={box} aria-label="Counts for every project">
      {items.map((c) => (
        <li key={c.word}>
          <a
            href={c.href}
            className={cn(
              "flex items-center gap-xs whitespace-nowrap hover:underline",
              c.n > 0 ? "font-semibold text-bar-text" : "text-bar-muted"
            )}
          >
            <span
              aria-hidden
              className={cn(
                "size-2.5 shrink-0",
                c.n === 0
                  ? "rounded-full border border-bar-muted"
                  : c.glyph === "blocked"
                    ? "rounded-[1px] bg-sig-red"
                    : "rounded-full bg-sig-amber"
              )}
            />
            <span className="tabular-nums">{c.n}</span> {c.word}
          </a>
        </li>
      ))}
    </ul>
  );
}
