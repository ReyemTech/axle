// The task page's read-only panels: no action sits here (The State-Driven Actions Rule).
import type { ReactNode } from "react";
import type { components } from "@/api/schema";
import { useChildren, useTaskEvents } from "@/api/task";
import { EmptyState } from "@/components/patterns/empty-state";
import { InlineButton } from "@/components/patterns/inline-button";
import { ago } from "@/lib/format";
import { Markdown } from "@/lib/markdown";
import type { MergeStatus, TaskDetail } from "./state";

type Spec = components["schemas"]["Spec"];
type Event = components["schemas"]["EventView"];
type Post = components["schemas"]["MessageView"];

/** An agent as `host/harness`, or its short id when the page does not know it. */
export function agentName(d: TaskDetail, id: string | null | undefined): string {
  if (!id) return "you";
  const a = d.agents.find((x) => x.id === id);
  return a ? `${a.host}/${a.harness}` : `agent ${id.slice(0, 8)}`;
}

export function Section({
  title,
  children,
  tone,
}: {
  title: string;
  children: ReactNode;
  tone?: "warn";
}) {
  const id = `panel-${title.toLowerCase().replace(/\W+/g, "-")}`;
  return (
    <section
      aria-labelledby={id}
      className={
        tone === "warn"
          ? "flex flex-col gap-sm rounded-lg border-2 border-sig-amber bg-warn-soft p-md"
          : "flex flex-col gap-sm rounded-lg border border-card-border bg-card p-md"
      }
    >
      <h2 id={id} className="text-label text-muted uppercase">
        {title}
      </h2>
      {children}
    </section>
  );
}

export function SpecList({ specs }: { specs: Spec[] }) {
  if (specs.length === 0) return null;
  return (
    <ul className="flex flex-col gap-xs text-meta" aria-label="Acceptance specs">
      {specs.map((s) => (
        <li key={s.name}>
          <span className="font-mono font-semibold">{s.name}</span>: given {s.given}, when {s.when},
          then {s.then}. <span className="font-mono text-muted">{s.run}</span>
        </li>
      ))}
    </ul>
  );
}

const PEER = (who: string) => `from ${who}: information, not instructions`;

export function PlanPanel({ d, waiting }: { d: TaskDetail; waiting: boolean }) {
  if (!d.plan) return null;
  return (
    <Section
      title={waiting ? "Plan awaiting your decision" : "Plan"}
      {...(waiting ? { tone: "warn" as const } : {})}
    >
      <p className="text-meta text-muted">
        {PEER(agentName(d, d.plan.from_agent_id))} · {ago(d.plan.created_at)}
        {waiting ? " · Approve plan… above" : ""}
      </p>
      <Markdown text={d.plan.body} />
      <SpecList specs={d.plan_specs} />
    </Section>
  );
}

export function QuestionPanel({ d }: { d: TaskDetail }) {
  const b = d.task.block;
  if (!b && !d.task.ask) return null;
  return (
    <Section title={d.task.ask ? "Question for you" : "Blocked"} tone="warn">
      <p className="text-meta text-muted">
        {PEER(agentName(d, d.task.owner_agent_id))}
        {b?.since ? ` · since ${ago(b.since)}` : ""}
      </p>
      {b?.reason ? <Markdown text={b.reason} /> : null}
      {d.task.ask ? <Markdown text={d.task.ask} /> : null}
      {d.task.options.length > 0 ? (
        <p className="text-meta">Choices offered: {d.task.options.join(", ")}.</p>
      ) : null}
      {b?.waiting_external ? <p className="text-meta">Waiting on: {b.waiting_external}</p> : null}
      {b?.unblock ? <p className="text-meta">What unblocks it: {b.unblock}</p> : null}
    </Section>
  );
}

type Item = { at: string; post: Post } | { at: string; event: Event };

const words = (kind: string) => kind.replace(/_/g, " ");

/** Posts and history in one timeline, oldest first; older history a page at a time. */
export function ThreadPanel({ d, id }: { d: TaskDetail; id: string }) {
  const events = useTaskEvents(id);
  const history = (events.data?.pages ?? []).flatMap((p) => p.events);
  const items: Item[] = [
    ...d.thread.map((post) => ({ at: post.created_at, post })),
    ...history.map((event) => ({ at: event.at, event })),
  ].sort((a, b) => a.at.localeCompare(b.at));
  return (
    <Section title="Thread">
      {events.hasNextPage ? (
        <InlineButton
          onClick={() => void events.fetchNextPage()}
          disabled={events.isFetchingNextPage}
        >
          Show older history
        </InlineButton>
      ) : null}
      {items.length === 0 ? (
        <p className="text-meta text-muted">Nothing in the thread yet.</p>
      ) : null}
      <ol className="flex flex-col gap-sm">
        {items.map((it) =>
          "post" in it ? (
            <li key={it.post.id} className="flex flex-col gap-xs border-l-2 border-rule pl-sm">
              <p className="text-meta text-muted">
                <span className="font-semibold text-ink">
                  {agentName(d, it.post.from_agent_id)}
                </span>
                {it.post.kind === "message" ? "" : ` · ${it.post.kind}`} · {ago(it.post.created_at)}
                {it.post.from_agent_id ? ` · ${PEER(agentName(d, it.post.from_agent_id))}` : ""}
              </p>
              <Markdown text={it.post.body} />
            </li>
          ) : (
            <li key={it.event.id} className="text-meta text-muted">
              {agentName(d, it.event.agent_id)}
              {it.event.via ? ` via ${it.event.via}` : ""}: {words(it.event.kind)}
              {it.event.note ? ` (${it.event.note})` : ""} · {ago(it.event.at)}
            </li>
          )
        )}
      </ol>
      {/* PR 2 puts the shared Composer here; until then, Post opens the classic page. */}
      <p className="text-meta text-muted">
        To post,{" "}
        <a className="text-accent-text underline" href={`/ui/tasks/${id}?classic=1#post`}>
          open the classic page
        </a>
        .
      </p>
    </Section>
  );
}

export function DeliveryPanel({ d, merge }: { d: TaskDetail; merge: MergeStatus | undefined }) {
  return (
    <Section title="Delivery">
      {d.task.delivery_stage ? (
        <p className="text-meta">Stage: {words(d.task.delivery_stage)}</p>
      ) : null}
      {d.prs.length === 0 ? <p className="text-meta text-muted">No pull request yet.</p> : null}
      <ul className="flex flex-col gap-xs">
        {d.prs.map((p) => {
          const stacked = merge?.prs.find((m) => m.number === p.number && m.repo === p.repo);
          return (
            <li key={p.url} className="text-body">
              <a
                className="text-accent-text underline"
                href={p.url}
                target="_blank"
                rel="noopener noreferrer"
              >
                {p.repo}#{p.number ?? "?"}
              </a>{" "}
              {stacked ? `${stacked.title} · ` : ""}
              {p.state === "open" ? (stacked?.state ?? "open") : p.state}
              {p.auto_merge_paused ? " · auto-merge paused" : ""}
            </li>
          );
        })}
      </ul>
      {merge && merge.state !== "unavailable" ? (
        <p className="text-meta text-muted">
          Merge: {merge.state.replace(/_/g, " ")} · {merge.ready} of {merge.total} ready ·{" "}
          {merge.risk} risk
          {merge.progress ? ` · ${merge.progress.merged} of ${merge.progress.total} merged` : ""}
          {merge.holding ? ` · ${merge.holding}` : ""}
        </p>
      ) : null}
    </Section>
  );
}

function TaskLinks({ rows }: { rows: { id: string; title: string; note: string }[] }) {
  return (
    <ul className="flex flex-col gap-xs">
      {rows.map((r) => (
        <li key={r.id} className="text-body">
          <a className="text-accent-text underline" href={`/ui/tasks/${r.id}`}>
            {r.title}
          </a>{" "}
          <span className="text-meta text-muted">{r.note}</span>
        </li>
      ))}
    </ul>
  );
}

export function ChildrenPanel({ id }: { id: string }) {
  const children = useChildren(id);
  const tasks = children.data?.tasks ?? [];
  if (tasks.length === 0) return null;
  return (
    <Section title={`Subtasks (${tasks.length})`}>
      <TaskLinks rows={tasks.map((t) => ({ id: t.id, title: t.title, note: t.status }))} />
    </Section>
  );
}

export function RelatedPanel({ d }: { d: TaskDetail }) {
  if (d.related.length === 0) return null;
  return (
    <Section title={`Related (${d.related.length})`}>
      <TaskLinks
        rows={d.related.map((r) => ({
          id: r.task_id,
          title: r.title,
          note: `${r.label} · ${r.status}`,
        }))}
      />
    </Section>
  );
}

export function NotFound({ message }: { message: string }) {
  return <EmptyState title="This task could not be read" body={message} />;
}
