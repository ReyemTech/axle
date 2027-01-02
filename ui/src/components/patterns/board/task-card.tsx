import type { BoardCard } from "@/api/board";
import { Button } from "@/components/ui/button";
import { Dialog } from "@/components/ui/dialog";
import { shortId } from "@/components/patterns/shell/palette";
import { StateLabel } from "@/components/patterns/state-label";
import { aspectOf, type MoveOption } from "@/lib/board";
import { cn } from "@/lib/utils";

/** A text chip: the word carries the meaning, the tone only echoes it. */
function Chip({ tone, children }: { tone: "warn" | "danger" | "quiet"; children: string }) {
  return (
    <span
      className={cn(
        "rounded-sm border px-xs text-meta font-semibold",
        tone === "danger" && "border-danger-border bg-danger-soft text-danger",
        tone === "warn" && "border-sig-amber bg-warn-soft text-warn",
        tone === "quiet" && "border-rule-strong text-muted"
      )}
    >
      {children}
    </span>
  );
}

const minutes = (s: number) =>
  s <= 0
    ? "lease expired"
    : s < 3600
      ? `lease ${Math.ceil(s / 60)}m left`
      : `lease ${Math.floor(s / 3600)}h left`;

/** A card's chips, in words (The Never Glyph Or Colour Alone Rule). */
export function cardChips(card: BoardCard): { tone: "warn" | "danger" | "quiet"; text: string }[] {
  const chips: { tone: "warn" | "danger" | "quiet"; text: string }[] = [];
  const p = card.task.priority;
  if (p === "urgent") chips.push({ tone: "danger", text: "urgent priority" });
  if (p === "high") chips.push({ tone: "warn", text: "high priority" });
  if (p === "low") chips.push({ tone: "quiet", text: "low priority" });
  if (card.urgent) chips.push({ tone: "danger", text: "urgent mail" });
  if (card.task.plan_state === "submitted") chips.push({ tone: "warn", text: "plan awaiting you" });
  const [first, ...more] = card.blocked_by;
  if (first)
    chips.push({
      tone: "danger",
      text: `blocked by ${shortId(first)}${more.length > 0 ? ` +${more.length}` : ""}`,
    });
  if (card.in_pr) chips.push({ tone: "quiet", text: "PR open · agent working" });
  else if (card.stage)
    chips.push({
      tone: "quiet",
      text: `${card.waiting_for ? "waiting for" : "at"} ${card.stage.replace("_", " ")}`,
    });
  if (card.lease)
    chips.push({
      tone: card.lease.left * 5 < card.lease.ttl ? "warn" : "quiet",
      text: minutes(card.lease.left),
    });
  return chips;
}

/**
 * A board card: title link, short id, state in words, the project on an all-projects board,
 * its chips, and **Move to…** when it has a valid move (the touch and keyboard path).
 */
export function TaskCard({
  card,
  project,
  moves,
  onMove,
}: {
  card: BoardCard;
  /** The project's `org › repo`, on an all-projects board. */
  project?: string | undefined;
  moves: MoveOption[];
  onMove: () => void;
}) {
  const t = card.task;
  const blocked = t.status === "blocked";
  return (
    <article
      aria-label={t.title}
      className={cn(
        "flex flex-col gap-xs rounded-md border bg-card px-md py-sm",
        blocked ? "border-danger-border bg-danger-soft" : "border-card-border"
      )}
    >
      <a
        href={`/ui/tasks/${t.id}`}
        className="text-title underline decoration-rule-strong underline-offset-3 hover:decoration-ink"
      >
        {t.title}
      </a>
      <div className="flex flex-wrap items-center gap-x-sm gap-y-xs">
        <StateLabel aspect={aspectOf(t.status)} label={t.status} />
        <span className="font-mono text-meta text-muted">{shortId(t.id)}</span>
        {project ? <span className="text-meta text-muted">{project}</span> : null}
      </div>
      {cardChips(card).length > 0 ? (
        <div className="flex flex-wrap gap-xs">
          {cardChips(card).map((c) => (
            <Chip key={c.text} tone={c.tone}>
              {c.text}
            </Chip>
          ))}
        </div>
      ) : null}
      {moves.length > 0 ? (
        <div>
          <Button size="sm" onClick={onMove} aria-label={`Move to…: ${t.title}`}>
            Move to…
          </Button>
        </div>
      ) : null}
    </article>
  );
}

/**
 * The Move sheet: one button per valid target, each saying what it does. A bottom sheet on a
 * phone; Esc and **Close** leave it.
 */
export function MoveSheet({
  title,
  moves,
  onMove,
  onClose,
  pending,
}: {
  /** The task's title; the sheet is closed when null. */
  title: string | null;
  moves: MoveOption[];
  onMove: (m: MoveOption) => void;
  onClose: () => void;
  pending?: boolean;
}) {
  return (
    <Dialog
      open={title !== null}
      onOpenChange={(o) => {
        if (!o) onClose();
      }}
      title={`Move "${title ?? ""}"`}
      description="Only the moves its state allows."
    >
      <ul className="flex flex-col gap-sm">
        {moves.map((m) => (
          <li key={m.to} className="flex flex-col items-start gap-xs">
            <Button variant="primary" disabled={pending ?? false} onClick={() => onMove(m)}>
              {m.label}
            </Button>
            <span className="text-meta text-muted">{m.detail}</span>
          </li>
        ))}
      </ul>
    </Dialog>
  );
}
