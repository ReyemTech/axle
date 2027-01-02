import { useId, useState, type MouseEvent } from "react";
import type { ChatAgentRow } from "@/api/chat";
import { Input } from "@/components/ui/input";
import { peerState } from "@/lib/chat";
import { ago } from "@/lib/format";
import { matchesQuery } from "@/lib/project";
import { cn } from "@/lib/utils";
import { StateLabel } from "../state-label";

/** The chat href of an agent: the same URL the classic page uses. */
export const chatHref = (agent: string) => `/ui/chat/${agent}`;

/**
 * Runs `open` for a plain click on an in-app link (so the page switches without a reload)
 * and leaves a modified click (new tab, new window) to the browser.
 */
export function inApp(open: () => void) {
  return (e: MouseEvent<HTMLAnchorElement>) => {
    if (e.button !== 0 || e.metaKey || e.ctrlKey || e.shiftKey || e.altKey) return;
    e.preventDefault();
    open();
  };
}

export interface AgentListProps {
  rows: ChatAgentRow[];
  /** Each row's `project · host · harness`. */
  name: (row: ChatAgentRow) => string;
  /** The agent whose conversation is open. */
  current: string | null;
  onOpen: (agent: string) => void;
  loading?: boolean;
  /** The server's words when the list could not be read. */
  error?: string | null;
  className?: string;
}

/**
 * Chat's agent list: a search field, then one link per agent, the most recent conversation
 * first. A row names the agent, its state in words, the task it holds, its last line and
 * how many of its messages you have not read; the open one is outlined and `aria-current`.
 */
export function AgentList({
  rows,
  name,
  current,
  onOpen,
  loading = false,
  error = null,
  className,
}: AgentListProps) {
  const id = useId();
  const [query, setQuery] = useState("");
  const shown = rows.filter((r) =>
    matchesQuery(
      [name(r), r.agent.task?.short_id ?? "", r.agent.task?.title ?? ""].join(" "),
      query
    )
  );
  const status = error
    ? `The agents could not be read: ${error}`
    : loading
      ? "Loading…"
      : rows.length === 0
        ? "No agents yet. Agents show here once a session connects."
        : shown.length === 0
          ? "No agent matches."
          : null;
  return (
    <nav aria-label="Chats" className={cn("flex min-w-0 flex-col gap-sm", className)}>
      <label htmlFor={id} className="sr-only">
        Search agents
      </label>
      <Input
        id={id}
        type="search"
        placeholder="Search agents"
        autoComplete="off"
        value={query}
        onChange={(e) => setQuery(e.target.value)}
      />
      {status ? (
        <p role="status" className={cn("text-body", error ? "text-danger" : "text-muted")}>
          {status}
        </p>
      ) : null}
      {shown.length > 0 ? (
        <ul className="flex flex-col divide-y divide-rule overflow-hidden rounded-lg border border-card-border bg-card">
          {shown.map((r) => {
            const state = peerState(r.agent.state);
            const here = r.agent.id === current;
            return (
              <li key={r.agent.id}>
                <a
                  href={chatHref(r.agent.id)}
                  onClick={inApp(() => onOpen(r.agent.id))}
                  aria-current={here ? "page" : undefined}
                  className={cn(
                    "flex flex-col gap-xs px-md py-sm text-ink no-underline hover:bg-surface-2 pointer-coarse:py-md",
                    here && "outline-2 -outline-offset-2 outline-ink"
                  )}
                >
                  <span className="flex items-baseline justify-between gap-sm">
                    <span className={cn("min-w-0 truncate", r.unread > 0 && "font-bold")}>
                      {name(r)}
                    </span>
                    {r.last ? (
                      <span className="shrink-0 text-meta text-muted">{ago(r.last.at)}</span>
                    ) : null}
                  </span>
                  <span className="flex flex-wrap items-center gap-sm">
                    <StateLabel aspect={state.aspect} label={state.word} />
                    {r.unread > 0 ? (
                      <span className="rounded-sm border border-card-border bg-band px-xs text-meta font-semibold">
                        {r.unread} unread
                      </span>
                    ) : null}
                  </span>
                  {r.agent.task ? (
                    <span className="truncate text-meta text-muted">
                      <span className="font-mono">{r.agent.task.short_id}</span>{" "}
                      {r.agent.task.title}
                    </span>
                  ) : null}
                  {r.last ? (
                    <span className="line-clamp-2 text-meta">
                      {r.last.direction === "to_agent" ? `You: ${r.last.text}` : r.last.text}
                    </span>
                  ) : null}
                </a>
              </li>
            );
          })}
        </ul>
      ) : null}
    </nav>
  );
}
