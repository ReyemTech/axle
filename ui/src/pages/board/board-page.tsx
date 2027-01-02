import { useState } from "react";
import { useBoard, useMoveCard, type BoardCard } from "@/api/board";
import { useProjects } from "@/api/usage";
import { useScope } from "@/app/scope";
import {
  BoardColumns,
  BoardPhoneColumns,
  BoardPhoneList,
  type RenderCard,
} from "@/components/patterns/board/board-view";
import { MoveSheet, TaskCard } from "@/components/patterns/board/task-card";
import { EmptyState } from "@/components/patterns/empty-state";
import { HeadActions } from "@/components/patterns/head-actions";
import { PageHead } from "@/components/patterns/page-head";
import { SelectField } from "@/components/patterns/select-field";
import { Shell } from "@/components/patterns/shell";
import { movesFor, phoneLayout } from "@/lib/board";
import { projectLabel } from "@/lib/project";
import { PHONE, useMedia } from "@/lib/use-media";

const PRIORITIES = [
  { value: "any", label: "Any priority" },
  { value: "urgent", label: "Urgent" },
  { value: "high", label: "High" },
  { value: "normal", label: "Normal" },
  { value: "low", label: "Low" },
];

/** The priority filter lives in the query string, so a view can be bookmarked. */
function initialPriority(): string {
  const p = new URLSearchParams(window.location.search).get("priority");
  return PRIORITIES.some((x) => x.value === p) && p ? p : "any";
}

/**
 * `/ui/board`: every column with its cards, each card's valid moves in the Move sheet. On a
 * phone, a list grouped by status (default) or one column at a time (`?phone=columns`).
 */
export function BoardPage() {
  const { project } = useScope();
  const [priority, setPriority] = useState(initialPriority);
  const board = useBoard(project, priority === "any" ? null : priority);
  const projects = useProjects();
  const move = useMoveCard();
  const phone = useMedia(PHONE);
  const [moving, setMoving] = useState<{ card: BoardCard; requested: boolean } | null>(null);

  const names = new Map(
    (projects.data?.projects ?? []).map((p) => [p.id, projectLabel(p.key, p.display_name).text])
  );
  const render: RenderCard = (card, requested) => (
    <TaskCard
      card={card}
      project={project ? undefined : names.get(card.task.project_id)}
      moves={movesFor(card, requested)}
      onMove={() => setMoving({ card, requested })}
    />
  );
  const choose = (v: string) => {
    const url = new URL(window.location.href);
    if (v === "any") url.searchParams.delete("priority");
    else url.searchParams.set("priority", v);
    window.history.replaceState(null, "", url);
    setPriority(v);
  };

  const data = board.data;
  const View = !phone
    ? BoardColumns
    : phoneLayout(window.location.search) === "columns"
      ? BoardPhoneColumns
      : BoardPhoneList;
  return (
    <Shell>
      <PageHead
        title="Board"
        meta="Every task by state, what needs you first in each column. Move to… on a card changes its state."
        actions={
          <HeadActions
            actions={[
              {
                label: "Open the Queue",
                primary: true,
                onSelect: () => window.location.assign("/ui/board/queue"),
              },
              { label: "Refresh", onSelect: () => void board.refetch() },
              {
                label: "Open the classic page",
                onSelect: () => window.location.assign("/ui/board?classic=1"),
              },
            ]}
          />
        }
      />
      <div className="grid grid-cols-1 gap-md @min-[40rem]:grid-cols-[minmax(0,16rem)]">
        <SelectField
          label="Priority"
          options={PRIORITIES}
          value={priority}
          onValueChange={choose}
        />
      </div>
      {board.error ? (
        <EmptyState title="The board could not be read" body={board.error.message} />
      ) : !data ? (
        <p className="text-body text-muted" role="status">
          Loading the board…
        </p>
      ) : (
        <View columns={data.columns} cap={data.cap} render={render} />
      )}
      <MoveSheet
        title={moving?.card.task.title ?? null}
        moves={moving ? movesFor(moving.card, moving.requested) : []}
        pending={move.isPending}
        onClose={() => setMoving(null)}
        onMove={(m) => {
          if (!moving) return;
          const t = moving.card.task;
          move.mutate({ id: t.id, to: m.to, title: t.title }, { onSettled: () => setMoving(null) });
        }}
      />
    </Shell>
  );
}
