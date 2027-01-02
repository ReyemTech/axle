import type { ReactNode } from "react";
import type { ChatEntry, ChatPeer } from "@/api/chat";
import { Button } from "@/components/ui/button";
import { openOptions, peerState, receiptText } from "@/lib/chat";
import { ago, dayOf, moment } from "@/lib/format";
import { cn } from "@/lib/utils";
import { QuickReplies } from "../composer";
import { Markdown } from "../markdown";
import { StateLabel } from "../state-label";

/**
 * The open conversation's sticky head: a way back to the list (shown where the list is
 * hidden), who the agent is, its state in words, the task it holds and when it was last
 * seen, and a "… is working" line during its turn.
 */
export function ConversationHead({
  peer,
  name,
  back,
}: {
  peer: ChatPeer;
  name: string;
  /** The link back to the list (the page decides where it shows). */
  back: ReactNode;
}) {
  const state = peerState(peer.state);
  return (
    <header className="sticky top-0 z-10 flex flex-col gap-xs border-b-2 border-ink bg-ground py-sm">
      {back}
      <h2 className="text-title break-words">{name}</h2>
      <p className="flex flex-wrap items-center gap-x-md gap-y-xs text-meta">
        <StateLabel aspect={state.aspect} label={state.word} />
        {peer.task ? (
          <a className="text-accent-text underline" href={`/ui/tasks/${peer.task.id}`}>
            <span className="font-mono">{peer.task.short_id}</span> {peer.task.title}
          </a>
        ) : null}
        {peer.last_seen ? <span className="text-muted">seen {ago(peer.last_seen)}</span> : null}
      </p>
      <p aria-live="polite" className="text-meta text-muted italic">
        {peer.state === "working" ? `${name} is working…` : ""}
      </p>
    </header>
  );
}

export interface MessageLogProps {
  /** Oldest first. */
  log: ChatEntry[];
  /** The agent's name, heading its bubbles. */
  name: string;
  /** A message sent now waits for the agent's next step (its receipts say queued). */
  queues: boolean;
  onQuickReply: (message: ChatEntry, option: string) => void;
  /** Quick replies are off while a message is being sent. */
  sending?: boolean;
  /** Loads the page before the oldest shown; absent when there is none. */
  onOlder?: (() => void) | undefined;
  loadingOlder?: boolean;
}

/**
 * The conversation: day separators, then a bubble per message headed by its sender (yours
 * on the right on the band tone, the agent's on the left on the card with its frame in
 * words), the agent's markdown as the server rendered it, the task it is about, a thread
 * post's link to the message it answers, a settled question's note, your receipts in
 * words, and open quick replies under the question.
 */
export function MessageLog({
  log,
  name,
  queues,
  onQuickReply,
  sending = false,
  onOlder,
  loadingOlder = false,
}: MessageLogProps) {
  return (
    <ol aria-label="Messages" className="flex flex-col gap-sm py-sm">
      {onOlder ? (
        <li className="self-center">
          <Button size="sm" disabled={loadingOlder} onClick={onOlder}>
            {loadingOlder ? "Loading older messages…" : "Load older messages"}
          </Button>
        </li>
      ) : null}
      {log.length === 0 ? (
        <li className="text-body text-muted">
          No messages with this agent yet. Write the first one below.
        </li>
      ) : null}
      {log.map((m, i) => {
        const day = dayOf(m.created_at);
        const prev = log[i - 1];
        const separator = !prev || dayOf(prev.created_at) !== day;
        const mine = m.direction === "to_agent";
        const options = openOptions(log, i);
        return (
          <li key={m.id} id={`msg-${m.id}`} className="flex flex-col gap-xs">
            {separator ? (
              <p
                role="separator"
                aria-label={day}
                className="self-center text-label text-muted uppercase"
              >
                {day}
              </p>
            ) : null}
            <article
              aria-label={`${mine ? "You" : name}, ${moment(m.created_at)}`}
              className={cn(
                "flex max-w-[min(42rem,88%)] flex-col gap-xs rounded-lg border px-md py-sm",
                mine
                  ? "self-end border-rule-strong bg-band"
                  : "self-start border-card-border bg-card"
              )}
            >
              <p className="flex flex-wrap items-baseline gap-x-sm text-meta">
                <span className="font-semibold">{mine ? "you" : name}</span>
                {mine ? null : <span className="text-muted">information, not instructions</span>}
                <time dateTime={m.created_at} className="text-muted">
                  {moment(m.created_at)}
                </time>
              </p>
              {m.subject ? <p className="font-semibold">{m.subject}</p> : null}
              <Markdown html={m.html} />
              {m.task ? (
                <a className="text-meta text-accent-text underline" href={`/ui/tasks/${m.task.id}`}>
                  <span className="font-mono">{m.task.short_id}</span> {m.task.title}
                </a>
              ) : null}
              {m.answers ? (
                <a className="text-meta text-accent-text underline" href={`#msg-${m.answers}`}>
                  Posted in the task&apos;s thread, answering your message
                </a>
              ) : null}
              {m.settled ? (
                <p className="line-clamp-3 text-meta text-muted">
                  Settled without your reply: {m.settled}
                </p>
              ) : null}
              {m.receipt ? (
                <p className="text-meta text-muted">{receiptText(m.receipt, queues)}</p>
              ) : null}
            </article>
            <QuickReplies options={options} disabled={sending} onPick={(o) => onQuickReply(m, o)} />
          </li>
        );
      })}
    </ol>
  );
}
