import { StateLabel } from "@/components/patterns/state-label";
import type { AgentWords } from "@/lib/agent";

export interface AgentRowProps {
  live: boolean;
  words: AgentWords;
  /** The session's machine account; absent for the normal login. */
  account?: string | null;
  /** The project's label, or absent for an agent with none. */
  project?: string | null;
  task?: { href: string; title: string } | null;
  chatHref: string;
}

/**
 * One agent on Home (a `RowList` row's content). Three wrapping lines: presence, agent,
 * account, project, Message this agent and when it was seen; the current task across the
 * full width; then the detail phrases. No part has a fixed width, so a long task or skill
 * list only adds lines (the classic row's squeezed right column, `axl-3a09b10e`).
 */
export function AgentRow({ live, words, account, project, task, chatHref }: AgentRowProps) {
  return (
    <>
      <StateLabel aspect={live ? "green" : "amber"} label={live ? "live" : "stale"} />
      <span className={`font-mono text-body [overflow-wrap:anywhere] ${live ? "" : "text-muted"}`}>
        {words.who}
        {account ? (
          <span className="text-muted">
            {" "}
            · <span className="sr-only">account </span>
            {account}
          </span>
        ) : null}
      </span>
      <span className="text-meta [overflow-wrap:anywhere]">
        {project ?? <span className="text-muted">no project</span>}
      </span>
      <a className="text-meta font-semibold text-accent-text underline" href={chatHref}>
        Message this agent
      </a>
      <span className="ms-auto text-meta whitespace-nowrap text-muted tabular-nums">
        {words.seen}
      </span>
      <span className="basis-full text-body [overflow-wrap:anywhere]" data-part="task">
        {task ? (
          <>
            <span className="sr-only">Working on </span>
            <a className="text-accent-text underline" href={task.href}>
              {task.title}
            </a>
          </>
        ) : (
          <span className="text-muted">No task</span>
        )}
      </span>
      {words.details.length > 0 ? (
        <span className="flex basis-full flex-wrap gap-x-md gap-y-xs text-meta text-muted">
          {words.details.map((d) => (
            <span key={d} className="[overflow-wrap:anywhere]">
              {d}
            </span>
          ))}
        </span>
      ) : null}
    </>
  );
}
