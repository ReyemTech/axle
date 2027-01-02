import { useEffect, useRef, useState } from "react";
import {
  conversationLog,
  useChatAgents,
  useConversation,
  useMarkRead,
  useQuickReply,
  useSendChat,
  type ChatAgentRow,
} from "@/api/chat";
import { useProjects } from "@/api/usage";
import { AgentList, chatHref, inApp } from "@/components/patterns/chat/agent-list";
import { ConversationHead, MessageLog } from "@/components/patterns/chat/conversation";
import { Composer } from "@/components/patterns/composer";
import { EmptyState } from "@/components/patterns/empty-state";
import { HeadActions } from "@/components/patterns/head-actions";
import { PageHead } from "@/components/patterns/page-head";
import { Shell } from "@/components/patterns/shell";
import { peerName } from "@/lib/chat";
import { cn } from "@/lib/utils";

/** The agent a Chat URL opens (`/ui/chat/<id>`), or null for the list. */
export function agentOf(path: string): string | null {
  const m = /^\/ui\/chat\/([^/]+)\/?$/.exec(path);
  return m?.[1] ? decodeURIComponent(m[1]) : null;
}

/** The open agent, kept in the URL; the browser's Back and Forward move between them. */
function useOpenAgent() {
  const [agent, setAgent] = useState(() => agentOf(window.location.pathname));
  useEffect(() => {
    const follow = () => setAgent(agentOf(window.location.pathname));
    window.addEventListener("popstate", follow);
    return () => window.removeEventListener("popstate", follow);
  }, []);
  const go = (next: string | null) => {
    window.history.pushState(null, "", next === null ? "/ui/chat" : chatHref(next));
    setAgent(next);
  };
  return [agent, go] as const;
}

function Conversation({
  agent,
  name,
  onBack,
}: {
  agent: string;
  name: (row: ChatAgentRow) => string;
  onBack: () => void;
}) {
  const conv = useConversation(agent);
  const markRead = useMarkRead();
  const sendChat = useSendChat();
  const quickReply = useQuickReply();
  const pages = conv.data?.pages ?? [];
  const log = conversationLog(pages);
  const peer = pages[0]?.agent;
  const newest = log.at(-1)?.id ?? null;
  const unread = log.some((m) => m.unread);
  const end = useRef<HTMLDivElement>(null);

  // Opening the conversation, and each new message while it is open, reads it.
  const { mutate: read } = markRead;
  useEffect(() => {
    if (unread) read(agent);
  }, [agent, newest, unread, read]);
  // A new newest message (or opening it) scrolls to it; loading older ones does not.
  useEffect(() => {
    if (newest !== null) end.current?.scrollIntoView({ block: "end" });
  }, [newest]);

  if (conv.error) {
    return <EmptyState title="The conversation could not be read" body={conv.error.message} />;
  }
  if (!peer) {
    return (
      <p role="status" className="text-body text-muted">
        Loading…
      </p>
    );
  }
  const who = name({ agent: peer, last: null, unread: 0 });
  return (
    <section aria-label={`Conversation with ${who}`} className="flex min-w-0 flex-col">
      <ConversationHead
        peer={peer}
        name={who}
        back={
          <a
            href="/ui/chat"
            className="text-meta font-semibold text-accent-text underline @min-[48rem]:hidden"
            onClick={inApp(onBack)}
          >
            Back to all chats
          </a>
        }
      />
      <MessageLog
        log={log}
        name={who}
        queues={peer.queues}
        sending={sendChat.isPending || quickReply.isPending}
        onQuickReply={(m, option) => quickReply.mutate({ agent, body: option, replyTo: m.id })}
        onOlder={conv.hasNextPage ? () => void conv.fetchNextPage() : undefined}
        loadingOlder={conv.isFetchingNextPage}
      />
      <div ref={end} />
      <Composer
        className="sticky bottom-0 z-10"
        label={`Message ${who}`}
        draftKey={`chat:${agent}`}
        onSend={(text) => sendChat.mutateAsync({ agent, body: text })}
        {...(peer.queues
          ? { hint: `${peerStateWord(peer.state)}: your message is queued until its next step.` }
          : {})}
      />
    </section>
  );
}

const peerStateWord = (state: string) => (state === "working" ? "Working" : "Offline");

/**
 * `/ui/chat` and `/ui/chat/<agent>`: your conversations with agents. On a wide screen the
 * agent list sits beside the open conversation; on a phone the list is the first screen and
 * a conversation takes the page, with Back. Data: the operator API's `chats/agents` routes
 * and `messages` to send.
 */
export function ChatPage() {
  const [agent, open] = useOpenAgent();
  const agents = useChatAgents();
  const projects = useProjects();
  const list = projects.data?.projects ?? [];
  const name = (row: ChatAgentRow) => peerName(row.agent, list);
  const going = (next: string | null) => {
    if (next !== agent) open(next);
  };
  // On a wide screen the list stays in view while the conversation scrolls.
  const side =
    "@min-[48rem]:sticky @min-[48rem]:top-md @min-[48rem]:max-h-[calc(100dvh-2rem)] @min-[48rem]:self-start @min-[48rem]:overflow-y-auto";
  return (
    <Shell>
      {/* On a phone an open conversation takes the page: its heading stays for assistive tech. */}
      {agent ? <h1 className="sr-only @min-[48rem]:hidden">Chat</h1> : null}
      <div className={agent ? "hidden @min-[48rem]:block" : undefined}>
        <PageHead
          title="Chat"
          meta="One conversation per agent, across its sessions. Your message reaches every session and wakes an idle one."
          actions={
            <HeadActions
              actions={[
                {
                  label: "Open the classic page",
                  onSelect: () => {
                    window.location.assign(`${agent ? chatHref(agent) : "/ui/chat"}?classic=1`);
                  },
                },
              ]}
            />
          }
        />
      </div>
      <div className="grid grid-cols-1 gap-lg @min-[48rem]:grid-cols-[20rem_minmax(0,1fr)]">
        <AgentList
          className={cn(side, agent && "hidden @min-[48rem]:flex")}
          rows={agents.data?.agents ?? []}
          name={name}
          current={agent}
          onOpen={going}
          loading={agents.isPending}
          error={agents.error?.message ?? null}
        />
        {agent ? (
          <Conversation agent={agent} name={name} onBack={() => going(null)} />
        ) : (
          <div className="hidden @min-[48rem]:block">
            <EmptyState
              title="Pick an agent to chat with"
              body="Your messages reach every session of it, and wake it when it is idle."
            />
          </div>
        )}
      </div>
    </Shell>
  );
}
