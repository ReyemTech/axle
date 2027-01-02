import { useState } from "react";
import {
  BULK_MAX,
  batches,
  useBacklog,
  useBulkApply,
  useBulkPreview,
  usePlanThis,
  useRank,
  useStartTask,
  type BulkAction,
} from "@/api/backlog";
import { useProjects } from "@/api/usage";
import { useScope } from "@/app/scope";
import { ConfirmDialog } from "@/components/patterns/confirm-dialog";
import { DataTable, type Column } from "@/components/patterns/data-table";
import { EmptyState } from "@/components/patterns/empty-state";
import { HeadActions, type HeadAction } from "@/components/patterns/head-actions";
import { PageHead } from "@/components/patterns/page-head";
import { SelectionBar } from "@/components/patterns/selection-bar";
import { Shell } from "@/components/patterns/shell";
import { ago, shortId } from "@/lib/format";
import { projectLabel } from "@/lib/project";
import {
  WAKE_WORDS,
  actionsFor,
  byAge,
  byPriority,
  byRank,
  byTitle,
  facts,
  flatten,
  previewNote,
  priorityWords,
  reasonWords,
  startConsequence,
  stillShown,
  type Intent,
  type Item,
} from "./backlog-model";

type Confirm = { kind: "start"; item: Item } | { kind: "bulk"; action: BulkAction; ids: string[] };

const plural = (n: number, one: string, many: string) => `${String(n)} ${n === 1 ? one : many}`;

/** What a bulk Start or Plan this will do, read from the server's preview once it opens. */
function BulkConfirm({
  action,
  ids,
  onClose,
  onConfirm,
}: {
  action: BulkAction;
  ids: string[];
  onClose: () => void;
  onConfirm: () => void;
}) {
  const preview = useBulkPreview(action, ids, true);
  const tasks = preview.data?.tasks ?? [];
  const acts = tasks.filter((t) => t.eligible);
  const skips = tasks.filter((t) => !t.eligible);
  const n = preview.data?.eligible ?? 0;
  const verb =
    action === "start"
      ? `Start ${plural(n, "task", "tasks")}`
      : `Request ${plural(n, "plan", "plans")}`;
  const line = (t: (typeof tasks)[number], note: string) => (
    <li key={t.id} className="text-body">
      <span className="font-semibold">{t.title ?? shortId(t.id)}</span>{" "}
      <span className="font-mono text-meta text-muted">{shortId(t.id)}</span>
      {note ? <span className="block text-meta text-muted">{note}</span> : null}
    </li>
  );
  return (
    <ConfirmDialog
      open
      onOpenChange={(o) => {
        if (!o) onClose();
      }}
      title={preview.isPending ? "Checking the selection…" : `${verb}?`}
      description={
        ids.length > BULK_MAX
          ? `${WAKE_WORDS[action]} The server takes ${String(BULK_MAX)} at a time, so this runs in ${String(batches(ids).length)} batches, one after another.`
          : WAKE_WORDS[action]
      }
      body={
        preview.isPending ? (
          <p className="text-body text-muted" role="status">
            Reading what each task would do…
          </p>
        ) : preview.error ? (
          <p className="text-body text-danger">
            Could not check the selection: {preview.error.message}
          </p>
        ) : (
          <div className="flex flex-col gap-sm">
            {acts.length > 0 ? (
              <ul aria-label="Will act on" className="flex flex-col gap-xs">
                {acts.map((t) => line(t, action === "start" ? previewNote(t) : ""))}
              </ul>
            ) : null}
            {skips.length > 0 ? (
              <>
                <p className="text-meta font-semibold text-muted">
                  Skipped: {plural(skips.length, "task", "tasks")}
                </p>
                <ul aria-label="Skipped" className="flex flex-col gap-xs">
                  {skips.map((t) => line(t, reasonWords(t.reason)))}
                </ul>
              </>
            ) : null}
          </div>
        )
      }
      confirmLabel={preview.isPending ? (action === "start" ? "Start" : "Request plans") : verb}
      confirmDisabled={n === 0}
      onConfirm={onConfirm}
    />
  );
}

/**
 * `/ui/backlog`: the work parked until you press Start, in the scope's projects. Rows are
 * ticked, and the PageHead (on a phone also the bar at the bottom) holds only what the
 * selection allows: one task's Start, Plan this and moves, or several tasks' bulk Start and
 * Plan this after a preview.
 */
export function BacklogPage() {
  const { project } = useScope();
  const backlog = useBacklog(project);
  const projects = useProjects();
  const start = useStartTask();
  const plan = usePlanThis();
  const rank = useRank();
  const bulk = useBulkApply();
  const [selected, setSelected] = useState<ReadonlySet<string>>(new Set());
  const [selectMode, setSelectMode] = useState(false);
  const [confirm, setConfirm] = useState<Confirm | null>(null);

  const sections = backlog.data?.sections ?? [];
  const { parked, active } = flatten(sections);
  const all = [...parked, ...active];
  const ticked = stillShown(selected, all);
  const names = new Map(
    (projects.data?.projects ?? []).map((p) => [p.id, projectLabel(p.key, p.display_name).text])
  );
  const clear = () => {
    setSelected(new Set());
    setSelectMode(false);
  };
  const act = (intent: Intent) => {
    switch (intent.kind) {
      case "start":
        if (startConsequence(intent.item.row)) setConfirm({ kind: "start", item: intent.item });
        else start.mutate(intent.item.row.task.id, { onSuccess: clear });
        return;
      case "plan":
        plan.mutate(intent.item.row.task.id, { onSuccess: clear });
        return;
      case "up":
      case "down": {
        const place = intent.kind === "up" ? intent.item.row.up : intent.item.row.down;
        rank.mutate({
          id: intent.item.row.task.id,
          after: place?.after ?? null,
          before: place?.before ?? null,
          project,
        });
        return;
      }
      case "clear":
        rank.mutate({ id: intent.item.row.task.id, clear: true });
        return;
      case "open":
        window.location.assign(`/ui/tasks/${intent.item.row.task.id}`);
        return;
      case "bulk":
        setConfirm({ kind: "bulk", action: intent.action, ids: intent.ids });
        return;
      case "clear-selection":
        clear();
    }
  };
  const busy = start.isPending || plan.isPending || rank.isPending || bulk.isPending;
  const offered: HeadAction[] = actionsFor(ticked).map((o) => ({
    label: o.label,
    onSelect: () => act(o.intent),
    ...(o.primary ? { primary: true } : {}),
    ...(o.intent.kind === "open" || o.intent.kind === "clear-selection" ? {} : { disabled: busy }),
  }));
  const pageActions: HeadAction[] = [
    { label: "Refresh", primary: true, onSelect: () => void backlog.refetch() },
    {
      label: "Open the classic page",
      onSelect: () => window.location.assign("/ui/backlog?classic=1"),
    },
  ];

  const many = project === null;
  const title = (i: Item) => (
    <div className={i.parent ? "flex flex-col gap-xs pl-lg" : "flex flex-col gap-xs"}>
      {i.parent ? (
        <span className="text-meta text-muted">Subtask of {i.parent.task.title}</span>
      ) : null}
      <span>
        <a className="font-semibold text-accent-text underline" href={`/ui/tasks/${i.row.task.id}`}>
          {i.row.task.title}
        </a>{" "}
        <span className="font-mono text-meta text-muted">{shortId(i.row.task.id)}</span>
      </span>
      {facts(i.row).length > 0 ? (
        <span className="text-meta text-muted">{facts(i.row).join(" · ")}</span>
      ) : null}
    </div>
  );
  const columns = (numbered: boolean): Column<Item>[] => [
    ...(numbered
      ? [{ key: "order", header: "#", cell: (i: Item) => i.order, numeric: true, sort: byRank }]
      : []),
    { key: "task", header: "Task", cell: title, sort: byTitle },
    { key: "plan", header: "Plan", cell: (i) => i.row.plan },
    {
      key: "priority",
      header: "Priority",
      cell: (i) => priorityWords(i.row.task.priority) || "Normal",
      sort: byPriority,
    },
    ...(many
      ? [
          {
            key: "project",
            header: "Project",
            cell: (i: Item) => names.get(i.projectId) ?? "unknown project",
          },
        ]
      : []),
    {
      key: "created",
      header: "Created",
      cell: (i) => `${i.row.created_by} · ${ago(i.row.task.created_at)}`,
      sort: byAge,
    },
  ];
  const filterText = (i: Item) =>
    [
      i.row.task.title,
      shortId(i.row.task.id),
      i.row.plan,
      ...facts(i.row),
      names.get(i.projectId) ?? "",
    ].join(" ");
  const selection = {
    selected,
    onChange: (next: Set<string>) => setSelected(next),
    label: (i: Item) => `Select: ${i.row.task.title}`,
    canSelect: (i: Item) => i.row.rankable,
    mode: selectMode,
    onMode: setSelectMode,
  };

  return (
    <Shell>
      <PageHead
        title="Backlog"
        meta={
          ticked.length > 0
            ? `${plural(ticked.length, "task", "tasks")} selected.`
            : "Work parked until you press Start: no agent claims it, is woken for it or is offered it. Tick tasks to start or plan them."
        }
        actions={<HeadActions actions={ticked.length > 0 ? offered : pageActions} />}
      />
      {backlog.error ? (
        <EmptyState title="The backlog could not be read" body={backlog.error.message} />
      ) : !backlog.isPending && parked.length === 0 && active.length === 0 ? (
        <EmptyState
          title="Nothing in the backlog"
          body="Create a task with Add to backlog, or have an agent bring a roadmap in."
        />
      ) : (
        <>
          {active.length > 0 ? (
            <section aria-labelledby="backlog-active" className="flex flex-col gap-sm">
              <h2 id="backlog-active" className="font-display text-headline">
                Started or being planned
              </h2>
              <DataTable
                caption="Started or being planned"
                columns={columns(false)}
                rows={active}
                rowKey={(i) => i.row.task.id}
                empty="Nothing started from the backlog."
                selection={selection}
              />
            </section>
          ) : null}
          <section aria-labelledby="backlog-parked" className="flex flex-col gap-sm">
            <h2 id="backlog-parked" className="font-display text-headline">
              Parked
            </h2>
            <DataTable
              caption="Parked tasks"
              columns={columns(true)}
              rows={parked}
              rowKey={(i) => i.row.task.id}
              empty="Nothing parked."
              loading={backlog.isPending}
              initialSort={{ key: "order" }}
              filter={filterText}
              selection={selection}
            />
          </section>
          <SelectionBar count={ticked.length} actions={offered} />
        </>
      )}
      {confirm?.kind === "start" ? (
        <ConfirmDialog
          open
          onOpenChange={(o) => {
            if (!o) setConfirm(null);
          }}
          title={`Start ${String(confirm.item.row.starts)} tasks?`}
          description={startConsequence(confirm.item.row)}
          confirmLabel={`Start ${String(confirm.item.row.starts)} tasks`}
          onConfirm={() => {
            start.mutate(confirm.item.row.task.id, { onSuccess: clear });
            setConfirm(null);
          }}
        />
      ) : null}
      {confirm?.kind === "bulk" ? (
        <BulkConfirm
          action={confirm.action}
          ids={confirm.ids}
          onClose={() => setConfirm(null)}
          onConfirm={() => {
            bulk.mutate({ action: confirm.action, ids: confirm.ids }, { onSuccess: clear });
            setConfirm(null);
          }}
        />
      ) : null}
    </Shell>
  );
}
