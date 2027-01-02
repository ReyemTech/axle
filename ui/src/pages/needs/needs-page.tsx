import { useState } from "react";
import {
  SNOOZES,
  useHideNeed,
  useNeedAction,
  useUnhideNeed,
  type HiddenNeed,
  type Need,
} from "@/api/needs";
import { useNeeds } from "@/api/shell";
import { useProjects } from "@/api/usage";
import { useScope } from "@/app/scope";
import { ActionSheet } from "@/components/patterns/action-sheet";
import { ConfirmDialog } from "@/components/patterns/confirm-dialog";
import { Disclosure } from "@/components/patterns/disclosure";
import { EmptyState } from "@/components/patterns/empty-state";
import { HeadActions } from "@/components/patterns/head-actions";
import { PageHead } from "@/components/patterns/page-head";
import { Shell } from "@/components/patterns/shell";
import { PeerText, RowAction, TaskCard, type MenuGroup } from "@/components/patterns/task-card";
import { span } from "@/lib/format";
import { projectLabel } from "@/lib/project";
import { canDismiss, cardActions, type CardAction } from "./need-actions";
import { SpecChange } from "./spec-change";

/** The action whose sheet or confirm is open, on which card. */
interface Asking {
  need: Need;
  action: CardAction;
}

/** Cards grouped by kind, in the server's order (its first card's place). */
export function groupByKind(needs: Need[]): { need: string; label: string; cards: Need[] }[] {
  const groups = new Map<string, { need: string; label: string; cards: Need[] }>();
  for (const n of needs) {
    const g = groups.get(n.need) ?? { need: n.need, label: n.label, cards: [] };
    g.cards.push(n);
    groups.set(n.need, g);
  }
  return [...groups.values()];
}

/** In a project scope: that project's cards and those about no project (as the classic page). */
export function inScope<T extends { project_key?: string | null }>(
  items: T[],
  key: string | null
): T[] {
  return key === null ? items : items.filter((n) => !n.project_key || n.project_key === key);
}

function Body({ n }: { n: Need }) {
  if (n.pending_spec_change?.reason)
    return <PeerText clip>{n.pending_spec_change.reason}</PeerText>;
  if (n.ask) return <PeerText>{n.ask}</PeerText>;
  if (n.plan_body) return <PeerText clip>{n.plan_body}</PeerText>;
  if (n.preview) return <PeerText clip>{n.preview}</PeerText>;
  return null;
}

/** What the sheet shows above its input: the whole plan, the question, the spec change or the preview. */
function SheetBody({
  n,
  show,
}: {
  n: Need;
  show: "plan" | "question" | "preview" | "spec" | undefined;
}) {
  const text = show === "plan" ? n.plan_body : show === "question" ? n.ask : n.preview;
  return (
    <>
      <p className="text-title">{n.title}</p>
      {show === "spec" && n.pending_spec_change ? (
        <SpecChange change={n.pending_spec_change} />
      ) : text ? (
        <PeerText>{text}</PeerText>
      ) : null}
      {n.stall_line ? <p className="text-meta text-muted">{n.stall_line}</p> : null}
    </>
  );
}

function Card({ n, onAsk }: { n: Need; onAsk: (a: CardAction) => void }) {
  const act = useNeedAction();
  const hide = useHideNeed();
  const actions = cardActions(n);
  const choose = (a: CardAction) => () => {
    if (!a.action) return;
    if (a.ask?.kind === "run") act.mutate({ need: n, action: a.action, label: a.label });
    else onAsk(a);
  };
  const [first, ...rest] = actions;
  const primary = first && {
    label: first.label,
    ...(first.href === undefined
      ? { onSelect: choose(first), disabled: act.isPending }
      : { href: first.href, external: first.external ?? false }),
  };
  const more: MenuGroup[] = [
    {
      label: "Actions",
      actions: rest.map((a) =>
        a.href === undefined
          ? { label: a.label, onSelect: choose(a) }
          : { label: a.label, href: a.href }
      ),
    },
    {
      label: "Hide for now",
      actions: [
        ...SNOOZES.map((s) => ({
          label: `Snooze for ${s.label}`,
          onSelect: () => hide.mutate({ need: n, for: s.value }),
        })),
        ...(canDismiss(n)
          ? [{ label: "Dismiss", onSelect: () => hide.mutate({ need: n, for: "dismiss" }) }]
          : []),
      ],
    },
  ];
  return (
    <TaskCard
      aspect={n.decision ? "amber" : "red"}
      state={n.decision ? "Waiting on you" : "Problem"}
      kind={n.label}
      title={n.title}
      href={n.href}
      meta={[
        n.project_key && projectLabel(n.project_key).text,
        n.agent && `from ${n.agent}`,
        `waiting ${span(Date.now() - Date.parse(n.since))}`,
        n.priority && n.priority !== "normal" && `${n.priority} priority`,
        n.stale && "stale: no answer for a while",
      ]}
      primary={primary}
      more={more}
    >
      <Body n={n} />
      {n.stall_line ? <p className="text-meta text-muted">{n.stall_line}</p> : null}
    </TaskCard>
  );
}

function AskFor({ asking, onClose }: { asking: Asking; onClose: () => void }) {
  const act = useNeedAction();
  const { need: n, action: a } = asking;
  if (!a.action || !a.ask) return null;
  const action = a.action;
  const send = (choice?: string, note?: string) =>
    act.mutate({ need: n, action, label: a.label, choice, note }, { onSuccess: onClose });
  if (a.ask.kind === "confirm")
    return (
      <ConfirmDialog
        open
        onOpenChange={(o) => {
          if (!o) onClose();
        }}
        title={`${a.label}?`}
        description={`${n.title}. ${a.ask.words}`}
        confirmLabel={a.label}
        danger={a.ask.danger ?? false}
        onConfirm={() => send()}
      />
    );
  if (a.ask.kind !== "sheet") return null;
  return (
    <ActionSheet
      open
      onOpenChange={(o) => {
        if (!o) onClose();
      }}
      title={a.label}
      choices={a.ask.choices ?? []}
      choicesLabel={
        action === "approve-plan" ? "Path" : action === "answer" ? "Answer" : "Quick reply"
      }
      choiceRequired={a.ask.choiceRequired ?? false}
      note={a.ask.note}
      noteRequired={a.ask.noteRequired ?? false}
      requireAny={a.ask.requireAny ?? false}
      submitLabel={a.label}
      pending={act.isPending}
      onSubmit={({ choice, note }) => send(choice, note)}
    >
      <SheetBody n={n} show={a.ask.show} />
    </ActionSheet>
  );
}

function HiddenRows({ title, rows, until }: { title: string; rows: HiddenNeed[]; until: boolean }) {
  const unhide = useUnhideNeed();
  if (rows.length === 0) return null;
  return (
    <section aria-label={title}>
      <Disclosure label={`${title} (${rows.length})`}>
        <ul className="flex flex-col divide-y divide-rule">
          {rows.map((h) => (
            <li key={h.key} className="flex flex-wrap items-center justify-between gap-sm py-sm">
              <span className="flex min-w-0 flex-col">
                <span className="text-meta text-muted">{h.label}</span>
                <a
                  href={h.href}
                  className="break-words text-ink underline-offset-2 hover:underline"
                >
                  {h.title}
                </a>
                {until && h.until ? (
                  <span className="text-meta text-muted">
                    until {new Date(h.until).toLocaleString()}
                  </span>
                ) : null}
              </span>
              <RowAction label="Restore" onSelect={() => unhide.mutate(h.key)} />
            </li>
          ))}
        </ul>
      </Disclosure>
    </section>
  );
}

/**
 * `/ui/needs`: everything waiting on you, one card per row on a phone, each with the action
 * that clears it; answers and approvals open as sheets. Data: the operator API's `needs`.
 */
export function NeedsPage() {
  const needs = useNeeds();
  const projects = useProjects();
  const { project } = useScope();
  const [asking, setAsking] = useState<Asking | null>(null);
  const scopeKey =
    project === null
      ? null
      : ((projects.data?.projects ?? []).find((p) => p.id === project)?.key ?? null);
  const cards = inScope(needs.data?.needs ?? [], scopeKey);
  const groups = groupByKind(cards);
  const count = cards.length;
  return (
    <Shell>
      <PageHead
        title="Needs you"
        meta={
          needs.isPending
            ? "Reading what waits on you…"
            : `${count} waiting on you${scopeKey ? ` in ${projectLabel(scopeKey).text} and about no project` : ""}. Decisions first; problems once they last their grace period.`
        }
        actions={
          <HeadActions
            actions={[
              { label: "Refresh", primary: true, onSelect: () => void needs.refetch() },
              {
                label: "Open the classic page",
                onSelect: () => window.location.assign("/ui/needs?classic=1"),
              },
            ]}
          />
        }
      />
      {needs.error ? (
        <EmptyState title="Needs you could not be read" body={needs.error.message} />
      ) : needs.isPending ? (
        <p className="text-body text-muted" role="status">
          Loading…
        </p>
      ) : count === 0 ? (
        <EmptyState
          title="Nothing needs you right now."
          body="Plans to approve, work requests, questions and problems an agent could not fix show here."
        />
      ) : (
        groups.map((g) => (
          <section key={g.need} aria-labelledby={`need-${g.need}`} className="flex flex-col gap-sm">
            <h2 id={`need-${g.need}`} className="font-display text-headline">
              {g.label} <span className="text-meta text-muted">({g.cards.length})</span>
            </h2>
            <div className="grid grid-cols-1 gap-sm @min-[64rem]:grid-cols-2">
              {g.cards.map((n) => (
                <Card key={n.key} n={n} onAsk={(action) => setAsking({ need: n, action })} />
              ))}
            </div>
          </section>
        ))
      )}
      <HiddenRows title="Snoozed" rows={inScope(needs.data?.snoozed ?? [], scopeKey)} until />
      <HiddenRows
        title="Dismissed"
        rows={inScope(needs.data?.dismissed ?? [], scopeKey)}
        until={false}
      />
      {asking ? (
        <AskFor
          key={`${asking.need.key}-${asking.action.label}`}
          asking={asking}
          onClose={() => setAsking(null)}
        />
      ) : null}
    </Shell>
  );
}
