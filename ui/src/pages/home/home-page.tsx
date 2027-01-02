import { ExternalLink } from "lucide-react";
import type { ReactNode } from "react";
import { useAgents, useRecent } from "@/api/home";
import { useNeeds } from "@/api/shell";
import { useProjects } from "@/api/usage";
import { useScope } from "@/app/scope";
import { AgentRow } from "@/components/patterns/agent-row";
import { EmptyState } from "@/components/patterns/empty-state";
import { HeadActions } from "@/components/patterns/head-actions";
import { PageHead } from "@/components/patterns/page-head";
import { HiddenRows, RowList, type Row } from "@/components/patterns/row-list";
import { Shell } from "@/components/patterns/shell";
import { StateLabel } from "@/components/patterns/state-label";
import { agentWords, type Agent } from "@/lib/agent";
import { ago } from "@/lib/format";
import { projectLabel } from "@/lib/project";

/** Decisions Home lists; the rest are a link away. */
export const DECISIONS_SHOWN = 5;

const plural = (n: number, one: string, many: string) => `${n} ${n === 1 ? one : many}`;

function Section({
  id,
  title,
  meta,
  link,
  children,
}: {
  id: string;
  title: string;
  meta: string;
  link?: ReactNode;
  children: ReactNode;
}) {
  return (
    <section aria-labelledby={id} className="flex flex-col gap-sm">
      <div className="flex flex-wrap items-baseline gap-x-md gap-y-xs">
        <h2 id={id} className="font-display text-headline">
          {title}
        </h2>
        <span className="text-meta text-muted">{meta}</span>
        {link ? <span className="ms-auto text-meta">{link}</span> : null}
      </div>
      {children}
    </section>
  );
}

const loading = (what: string) => (
  <p className="text-body text-muted" role="status">
    Loading {what}…
  </p>
);

const link = (href: string, words: string) => (
  <a className="font-semibold text-accent-text underline" href={href}>
    {words}
  </a>
);

/**
 * `/ui/`: Home, the glance view. What waits on you (from Needs you), who is working on what,
 * and what finished in the last two hours, in the project scope. Live through the event map
 * (agents are re-read every 30 s too: presence sends no event).
 */
export function HomePage() {
  const { project } = useScope();
  const needs = useNeeds();
  const agents = useAgents(project);
  const recent = useRecent(project);
  const projects = useProjects();
  const names = new Map(
    (projects.data?.projects ?? []).map((p) => [p.id, projectLabel(p.key, p.display_name).text])
  );
  const keys = new Map((projects.data?.projects ?? []).map((p) => [p.key, p.id]));
  const scopeName = project ? (names.get(project) ?? "this project") : "All projects";

  // A project scope keeps that project's cards and those about no project, as Needs you does.
  const cards = (needs.data?.needs ?? []).filter(
    (c) => !project || !c.project_key || keys.get(c.project_key) === project
  );
  const decisions = cards.filter((c) => c.decision);
  const problems = cards.length - decisions.length;
  const needsHref = "/ui/needs";

  const live = (agents.data?.agents ?? []).filter((a) => a.live);
  const stale = (agents.data?.agents ?? []).filter((a) => !a.live);
  const agentRow = (a: Agent): Row => ({
    key: a.id,
    content: (
      <AgentRow
        live={a.live}
        words={agentWords(a)}
        account={a.account ?? null}
        project={a.project_id ? (names.get(a.project_id) ?? null) : null}
        task={
          a.current_task
            ? { href: `/ui/tasks/${a.current_task.id}`, title: a.current_task.title }
            : null
        }
        chatHref={`/ui/chat/${a.id}`}
      />
    ),
  });

  return (
    <Shell>
      <PageHead
        title="Home"
        meta={`What waits on you, who is working and what just finished. Scope: ${scopeName}, updated live.`}
        actions={
          <HeadActions
            actions={[
              {
                label: "Open Needs you",
                primary: decisions.length > 0,
                onSelect: () => {
                  window.location.assign(needsHref);
                },
              },
              {
                label: "Refresh",
                primary: decisions.length === 0,
                onSelect: () => {
                  void needs.refetch();
                  void agents.refetch();
                  void recent.refetch();
                },
              },
              {
                label: "Open the classic page",
                onSelect: () => {
                  window.location.assign("/ui/?classic=1");
                },
              },
            ]}
          />
        }
      />

      <Section
        id="home-attention"
        title="Attention"
        meta={
          needs.data
            ? `${plural(decisions.length, "decision waits", "decisions wait")} on you · ${plural(problems, "problem", "problems")} agents are on`
            : "what waits on you"
        }
        link={link(needsHref, `Open Needs you (${cards.length} in all)`)}
      >
        {needs.error ? (
          <EmptyState title="Needs you could not be read" body={needs.error.message} />
        ) : needs.isPending ? (
          loading("what needs you")
        ) : decisions.length === 0 ? (
          <p className="text-body text-muted">Nothing waits on you.</p>
        ) : (
          <>
            <RowList
              label="Decisions waiting on you"
              rows={decisions.slice(0, DECISIONS_SHOWN).map((c) => ({
                key: c.key,
                content: (
                  <>
                    <StateLabel aspect="amber" label={c.label} />
                    <a
                      className="min-w-0 text-body [overflow-wrap:anywhere] text-accent-text underline"
                      href={c.task_id ? `/ui/tasks/${c.task_id}` : needsHref}
                    >
                      {c.title}
                    </a>
                    <span className="ms-auto text-meta whitespace-nowrap text-muted">
                      since {ago(c.since)}
                    </span>
                  </>
                ),
              }))}
            />
            {decisions.length > DECISIONS_SHOWN ? (
              <p className="text-meta text-muted">
                … {decisions.length - DECISIONS_SHOWN} more on Needs you.
              </p>
            ) : null}
          </>
        )}
      </Section>

      <Section
        id="home-agents"
        title={`Agents: ${live.length} live`}
        meta={`${plural(stale.length, "more", "more")} seen in the last 24 hours`}
      >
        {agents.error ? (
          <EmptyState title="Agents could not be read" body={agents.error.message} />
        ) : agents.isPending ? (
          loading("agents")
        ) : live.length + stale.length === 0 ? (
          <EmptyState
            title="No agents yet"
            body="An agent appears here when a machine connects."
            action={link("/ui/tokens#connect", "Connect a machine")}
          />
        ) : (
          <>
            {live.length === 0 ? (
              <p className="text-body text-muted">No agent is live right now.</p>
            ) : (
              <RowList label="Live agents" rows={live.map(agentRow)} />
            )}
            <HiddenRows label={`Show ${stale.length} stale`} rows={stale.map(agentRow)} />
          </>
        )}
      </Section>

      <Section
        id="home-recent"
        title="Recent"
        meta="finished in the last 2 hours"
        link={link("/ui/activity?view=finished", "Open Activity")}
      >
        {recent.error ? (
          <EmptyState title="Recent work could not be read" body={recent.error.message} />
        ) : recent.isPending ? (
          loading("recent work")
        ) : recent.data.tasks.length === 0 ? (
          <p className="text-body text-muted">Nothing finished in the last 2 hours.</p>
        ) : (
          <RowList
            label="Finished in the last 2 hours"
            rows={recent.data.tasks.map((t) => ({
              key: t.id,
              content: (
                <>
                  <StateLabel aspect="green" label="done" />
                  <a
                    className="min-w-0 text-body [overflow-wrap:anywhere] text-accent-text underline"
                    href={`/ui/tasks/${t.id}`}
                  >
                    {t.title}
                  </a>
                  <span className="text-meta">{names.get(t.project_id) ?? "a project"}</span>
                  {t.owner ? (
                    <span className="text-meta text-muted">
                      by <span className="font-mono">{t.owner}</span>
                    </span>
                  ) : null}
                  {t.pr && t.pr_url ? (
                    <a
                      className="inline-flex items-center gap-xs text-meta text-accent-text underline"
                      href={t.pr_url}
                      target="_blank"
                      rel="noreferrer"
                    >
                      {t.pr}
                      <ExternalLink aria-hidden className="size-3.5" />
                    </a>
                  ) : null}
                  <span className="ms-auto text-meta whitespace-nowrap text-muted">
                    {ago(t.done_at)}
                  </span>
                </>
              ),
            }))}
          />
        )}
      </Section>
    </Shell>
  );
}
