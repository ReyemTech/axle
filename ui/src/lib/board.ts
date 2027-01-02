// The Board's and the Queue's rules that are not layout: which moves a card offers, how a
// column is named, the phone layout flag, and a rank applied to the Queue before the server
// answers (docs/superpowers/specs/2027-01-02-board-queue-brief.md).
import type { BoardCard, BoardColumn, Move, Queue, Rank } from "@/api/board";
import type { Aspect } from "@/components/patterns/state-label";

export interface MoveOption {
  to: Move;
  /** The button's words ("Move to Backlog"). */
  label: string;
  /** What it does, under the button. */
  detail: string;
}

const OPEN: MoveOption = {
  to: "open",
  label: "Move to Open",
  detail: "Releases the claim: the agent stops holding it, and any agent may take it again.",
};
const BACKLOG: MoveOption = {
  to: "backlog",
  label: "Move to Backlog",
  detail: "Parks it: no agent starts it until you press Start.",
};
const DONE: MoveOption = {
  to: "done",
  label: "Move to Done",
  detail: "Completes it anyway, as done by you.",
};

/**
 * The moves the server can make from this card's state (The State-Driven Actions Rule):
 * none for a work request (decided on Needs you) or a done task.
 */
export function movesFor(card: BoardCard, requested = false): MoveOption[] {
  if (requested) return [];
  switch (card.task.status) {
    case "open":
      return [BACKLOG, DONE];
    case "planning":
      // A plan-only task (planned from the Backlog) can go back there.
      return card.task.plan_only ? [OPEN, BACKLOG] : [OPEN];
    case "claimed":
    case "blocked":
    case "review":
      return [OPEN, DONE];
    case "delivering":
      return [
        {
          to: "advance",
          label: "Move to the next stage",
          detail: "Takes its delivery on to the next enabled stage without waiting for it.",
        },
        OPEN,
        { ...DONE, detail: "Completes it anyway, skipping its remaining delivery stages." },
      ];
    default:
      return [];
  }
}

/** A status's signal aspect (DESIGN.md): red occupied or blocked, amber review, green done. */
export function aspectOf(status: string): Aspect {
  switch (status) {
    case "planning":
    case "claimed":
    case "blocked":
      return "red";
    case "review":
      return "amber";
    case "delivering":
    case "done":
      return "green";
    default:
      return "neutral";
  }
}

/** Every card a column holds, its lanes included. */
export function cardCount(c: BoardColumn): number {
  return c.cards.length + c.requested.length + c.gated.length;
}

/** The column's count in words: "2 cards", Done "3 unseen". */
export function countWords(c: BoardColumn): string {
  if (c.done) return `${c.done.unseen} unseen`;
  const n = cardCount(c);
  return `${n} ${n === 1 ? "card" : "cards"}`;
}

/** A stable id for a column (a stage column is one per stage). */
export function columnKey(c: BoardColumn): string {
  return c.stage ? `${c.status}-${c.stage}` : c.status;
}

/** What an empty column says. */
export function emptyWords(c: BoardColumn): string {
  if (c.stage) return `Nothing waiting for ${c.stage.replace("_", " ")}.`;
  return `Nothing ${c.label.toLowerCase()}.`;
}

/** The phone's board layout: `?phone=columns` is one column at a time, else the grouped list. */
export type PhoneLayout = "list" | "columns";

export function phoneLayout(search: string): PhoneLayout {
  return new URLSearchParams(search).get("phone") === "columns" ? "columns" : "list";
}

/** `rank` applied to the Queue as the server will, so a drop shows at once. */
export function reordered(queue: Queue, rank: Rank): Queue {
  return {
    groups: queue.groups.map((g) => {
      const from = g.items.findIndex((i) => i.task.id === rank.task);
      if (from < 0) return g;
      const items = [...g.items];
      const [moving] = items.splice(from, 1);
      if (!moving) return g;
      let to = from;
      if ("position" in rank) {
        to = { top: 0, up: from - 1, down: from + 1, bottom: items.length }[rank.position];
      } else if ("after" in rank) {
        const after = items.findIndex((i) => i.task.id === rank.after);
        to = after + 1;
      } else {
        return {
          ...g,
          items: [
            ...g.items.slice(0, from),
            { ...moving, ranked: false },
            ...g.items.slice(from + 1),
          ],
        };
      }
      items.splice(Math.max(0, Math.min(items.length, to)), 0, { ...moving, ranked: true });
      return { ...g, items };
    }),
  };
}

/** A drop's new neighbours: the ids above and below `id` once it sits at index `to`. */
export function neighbours(
  ids: string[],
  id: string,
  to: number
): { after: string | null; before: string | null } {
  const rest = ids.filter((x) => x !== id);
  return { after: rest[to - 1] ?? null, before: rest[to] ?? null };
}
