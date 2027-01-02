import {
  DndContext,
  KeyboardSensor,
  MouseSensor,
  closestCenter,
  useSensor,
  useSensors,
  type DragEndEvent,
} from "@dnd-kit/core";
import {
  SortableContext,
  sortableKeyboardCoordinates,
  useSortable,
  verticalListSortingStrategy,
} from "@dnd-kit/sortable";
import { CSS } from "@dnd-kit/utilities";
import { useEffect, useRef } from "react";
import type { Position, QueueItem } from "@/api/board";
import { Button } from "@/components/ui/button";
import { shortId } from "@/components/patterns/shell/palette";
import { neighbours } from "@/lib/board";

export type QueueMove =
  { position: Position } | { after: string | null; before: string | null } | { clear: true };

/**
 * After a move the focus stays on the moved row, so keys go on: the same button if the row
 * still has it, else its first button, else its drag handle (hidden on a touch screen).
 */
function refocus(id: string, key: string) {
  const shown = [...document.querySelectorAll<HTMLElement>(`[data-queue-key^="${id}:"]`)].filter(
    (e) => e.getClientRects().length > 0
  );
  const el =
    shown.find((e) => e.dataset.queueKey === `${id}:${key}`) ??
    shown.find((e) => !e.dataset.queueKey?.endsWith(":handle")) ??
    shown[0];
  el?.focus();
}

function Row({
  item,
  index,
  count,
  project,
  onMove,
}: {
  item: QueueItem;
  index: number;
  count: number;
  project?: string | undefined;
  onMove: (m: QueueMove, key: string) => void;
}) {
  const t = item.task;
  const { attributes, listeners, setNodeRef, transform, transition, isDragging } = useSortable({
    id: t.id,
  });
  const move = (key: string, m: QueueMove) => () => {
    onMove(m, key);
  };
  const buttons: { key: string; label: string; m: QueueMove }[] = [
    ...(index > 0
      ? [
          { key: "top", label: "Move to top", m: { position: "top" as const } },
          { key: "up", label: "Move up", m: { position: "up" as const } },
        ]
      : []),
    ...(index < count - 1
      ? [{ key: "down", label: "Move down", m: { position: "down" as const } }]
      : []),
    ...(item.ranked ? [{ key: "clear", label: "Clear rank", m: { clear: true as const } }] : []),
  ];
  return (
    <li
      ref={setNodeRef}
      // A CSSOM write, which style-src 'self' allows; no <style> element is added.
      style={{ transform: CSS.Transform.toString(transform), transition }}
      className={`flex flex-wrap items-center gap-x-md gap-y-xs rounded-md border border-card-border bg-card px-md py-xs ${isDragging ? "opacity-70" : ""}`}
    >
      <span className="w-6 text-right text-meta text-muted tabular-nums">{index + 1}</span>
      {/* The drag handle: a mouse, or Space, arrows, Space. No touch sensor: phones use the buttons. */}
      <span
        {...attributes}
        {...listeners}
        data-queue-key={`${t.id}:handle`}
        aria-label={`Drag to reorder: ${t.title}`}
        className="cursor-grab rounded-sm border border-rule px-xs text-meta text-muted pointer-coarse:hidden"
      >
        Drag
      </span>
      <div className="flex min-w-0 flex-1 flex-col">
        <a
          href={`/ui/tasks/${t.id}`}
          className="text-title underline decoration-rule-strong underline-offset-3 hover:decoration-ink"
        >
          {t.title}
        </a>
        <span className="text-meta text-muted">
          <span className="font-mono">{shortId(t.id)}</span>
          {project ? ` · ${project}` : ""}
          {` · ${item.reason}`}
        </span>
      </div>
      <div className="flex flex-wrap gap-xs">
        {buttons.map((b) => (
          <Button
            key={b.key}
            size="sm"
            data-queue-key={`${t.id}:${b.key}`}
            aria-label={`${b.label}: ${t.title}`}
            onClick={move(b.key, b.m)}
          >
            {b.label}
          </Button>
        ))}
      </div>
    </li>
  );
}

/**
 * One priority's Queue, in pick order: a mouse or keyboard drag on each row's handle, and
 * Move to top, Move up, Move down (only where valid) and Clear rank, the touch path.
 */
export function QueueList({
  label,
  items,
  projectName,
  onMove,
}: {
  label: string;
  items: QueueItem[];
  projectName?: ((id: string) => string | undefined) | undefined;
  onMove: (task: string, m: QueueMove) => void;
}) {
  // The row to focus once the move has rendered (its buttons change with its place).
  const focus = useRef<{ id: string; key: string } | null>(null);
  useEffect(() => {
    if (focus.current) refocus(focus.current.id, focus.current.key);
    focus.current = null;
  });
  const sensors = useSensors(
    useSensor(MouseSensor),
    useSensor(KeyboardSensor, { coordinateGetter: sortableKeyboardCoordinates })
  );
  const ids = items.map((i) => i.task.id);
  const onDragEnd = ({ active, over }: DragEndEvent) => {
    if (!over || active.id === over.id) return;
    const id = String(active.id);
    onMove(id, neighbours(ids, id, ids.indexOf(String(over.id))));
  };
  return (
    <DndContext sensors={sensors} collisionDetection={closestCenter} onDragEnd={onDragEnd}>
      <SortableContext items={ids} strategy={verticalListSortingStrategy}>
        <ol aria-label={label} className="flex flex-col gap-xs">
          {items.map((item, i) => (
            <Row
              key={item.task.id}
              item={item}
              index={i}
              count={items.length}
              project={projectName?.(item.task.project_id)}
              onMove={(m, key) => {
                focus.current = { id: item.task.id, key };
                onMove(item.task.id, m);
              }}
            />
          ))}
        </ol>
      </SortableContext>
    </DndContext>
  );
}
