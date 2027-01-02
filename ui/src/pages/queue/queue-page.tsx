import { useQueue, useRank } from "@/api/board";
import { useProjects } from "@/api/usage";
import { useScope } from "@/app/scope";
import { EmptyState } from "@/components/patterns/empty-state";
import { HeadActions } from "@/components/patterns/head-actions";
import { PageHead } from "@/components/patterns/page-head";
import { QueueList } from "@/components/patterns/queue-list";
import { Shell } from "@/components/patterns/shell";
import { reordered } from "@/lib/board";
import { projectLabel } from "@/lib/project";

const title = (p: string) => `${p.charAt(0).toUpperCase()}${p.slice(1)} priority`;

/**
 * `/ui/board/queue`: open tasks by priority in the order autonomy offers them, each ranked
 * within its priority by a drag (mouse or keyboard) or Move to top, Move up, Move down.
 */
export function QueuePage() {
  const { project } = useScope();
  const queue = useQueue(project);
  const projects = useProjects();
  const rank = useRank(project, reordered);
  const names = new Map(
    (projects.data?.projects ?? []).map((p) => [p.id, projectLabel(p.key, p.display_name).text])
  );
  const groups = queue.data?.groups.filter((g) => g.items.length > 0) ?? [];
  return (
    <Shell>
      <PageHead
        title="Queue"
        meta="Open tasks by priority, each group in the order autonomy offers them: tasks others wait on first, then your rank, then the oldest. Drag a task or use its Move buttons to rank it within its priority."
        actions={
          <HeadActions
            actions={[
              { label: "Refresh", primary: true, onSelect: () => void queue.refetch() },
              { label: "Open the board", onSelect: () => window.location.assign("/ui/board") },
              {
                label: "Open the classic page",
                onSelect: () => window.location.assign("/ui/board/queue?classic=1"),
              },
            ]}
          />
        }
      />
      {queue.error ? (
        <EmptyState title="The Queue could not be read" body={queue.error.message} />
      ) : !queue.data ? (
        <p className="text-body text-muted" role="status">
          Loading the Queue…
        </p>
      ) : groups.length === 0 ? (
        <EmptyState
          title="No open tasks."
          action={
            <a className="font-semibold text-accent-text underline" href="/ui/board">
              Back to the board
            </a>
          }
        />
      ) : (
        groups.map((g) => (
          <section
            key={g.priority}
            aria-labelledby={`queue-${g.priority}`}
            className="flex flex-col gap-sm"
          >
            <h2 id={`queue-${g.priority}`} className="font-display text-headline">
              {`${title(g.priority)} · ${g.items.length} ${g.items.length === 1 ? "task" : "tasks"}`}
            </h2>
            <QueueList
              label={title(g.priority)}
              items={g.items}
              projectName={project ? undefined : (id) => names.get(id)}
              onMove={(task, m) => void rank.rank({ task, ...m }).catch(() => undefined)}
            />
          </section>
        ))
      )}
    </Shell>
  );
}
