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
  arrayMove,
  sortableKeyboardCoordinates,
  useSortable,
  verticalListSortingStrategy,
} from "@dnd-kit/sortable";
import { CSS } from "@dnd-kit/utilities";
import { useState } from "react";
import { Button } from "@/components/ui/button";
import { DropdownMenu } from "@/components/ui/dropdown-menu";

type Position = "top" | "up" | "down" | "bottom";

function moved(items: string[], id: string, to: Position): string[] {
  const i = items.indexOf(id);
  const j = { top: 0, up: i - 1, down: i + 1, bottom: items.length - 1 }[to];
  return j < 0 || j >= items.length ? items : arrayMove(items, i, j);
}

function Row({
  id,
  items,
  onMove,
}: {
  id: string;
  items: string[];
  onMove: (to: Position) => void;
}) {
  const { attributes, listeners, setNodeRef, transform, transition, isDragging } = useSortable({
    id,
  });
  const i = items.indexOf(id);
  return (
    <li
      ref={setNodeRef}
      // A CSSOM write, which style-src 'self' allows; no <style> element is added.
      style={{ transform: CSS.Transform.toString(transform), transition }}
      className={`flex items-center justify-between gap-md rounded-md border border-card-border bg-card px-md py-xs ${isDragging ? "opacity-70" : ""}`}
    >
      <span
        {...attributes}
        {...listeners}
        className="cursor-grab rounded-sm px-xs focus-visible:outline-2"
        aria-label={`Reorder ${id}`}
      >
        {id}
      </span>
      {/* Touch and the keyboard path without a drag: the owner's "Move to…". */}
      <DropdownMenu
        trigger={<Button size="sm">Move to…</Button>}
        actions={[
          { label: "Move to top", onSelect: () => onMove("top"), disabled: i === 0 },
          { label: "Move up", onSelect: () => onMove("up"), disabled: i === 0 },
          { label: "Move down", onSelect: () => onMove("down"), disabled: i === items.length - 1 },
          {
            label: "Move to bottom",
            onSelect: () => onMove("bottom"),
            disabled: i === items.length - 1,
          },
        ]}
      />
    </li>
  );
}

/**
 * The drag-and-drop choice (dnd-kit): a mouse or keyboard drag (Space, arrows, Space), no
 * touch sensor, and a "Move to…" menu on every row. Spike only; no page uses it yet.
 */
export function SortableDemo() {
  const [items, setItems] = useState(["axl-1 Board view", "axl-2 Queue rank", "axl-3 DnD spike"]);
  const sensors = useSensors(
    useSensor(MouseSensor),
    useSensor(KeyboardSensor, { coordinateGetter: sortableKeyboardCoordinates })
  );
  const onDragEnd = ({ active, over }: DragEndEvent) => {
    if (over && active.id !== over.id) {
      setItems((xs) => arrayMove(xs, xs.indexOf(String(active.id)), xs.indexOf(String(over.id))));
    }
  };
  return (
    <DndContext sensors={sensors} collisionDetection={closestCenter} onDragEnd={onDragEnd}>
      <SortableContext items={items} strategy={verticalListSortingStrategy}>
        <ol aria-label="Sortable queue" className="flex w-96 flex-col gap-xs">
          {items.map((id) => (
            <Row
              key={id}
              id={id}
              items={items}
              onMove={(to) => setItems((xs) => moved(xs, id, to))}
            />
          ))}
        </ol>
      </SortableContext>
    </DndContext>
  );
}
