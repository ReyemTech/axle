// Chat's reads and writes: the agent list, one conversation (paged back in time), marking it
// read and sending. All sit under `queryKeys.chats()`, which `message.created` invalidates.
import { useInfiniteQuery, useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { api, unwrap } from "./client";
import { queryKeys } from "./queryKeys";
import type { components } from "./schema";
import { useMutationToast } from "./useMutationToast";

export type ChatAgentRow = components["schemas"]["ChatAgentRow"];
export type ChatPeer = components["schemas"]["ChatPeerView"];
export type ChatEntry = components["schemas"]["ChatEntry"];

/**
 * The agent's turn state sends no public event, so the list and the open conversation are
 * also re-read on a timer while the tab is visible, as the classic page polls.
 */
export const AGENTS_REFRESH_MS = 30_000;
export const CONVERSATION_REFRESH_MS = 15_000;

export function useChatAgents() {
  return useQuery({
    queryKey: queryKeys.chatAgents(),
    queryFn: async ({ signal }) => unwrap(await api.GET("/v1/operator/chats/agents", { signal })),
    refetchInterval: AGENTS_REFRESH_MS,
    refetchIntervalInBackground: false,
  });
}

/** The conversation with `agent`: the newest page first, older ones as they are loaded. */
export function useConversation(agent: string | null) {
  return useInfiniteQuery({
    queryKey: queryKeys.conversation(agent ?? ""),
    queryFn: async ({ pageParam, signal }) =>
      unwrap(
        await api.GET("/v1/operator/chats/agents/{id}", {
          params: {
            path: { id: agent ?? "" },
            query: pageParam === null ? {} : { before: pageParam },
          },
          signal,
        })
      ),
    initialPageParam: null as string | null,
    getNextPageParam: (page) => page.older ?? undefined,
    enabled: agent !== null,
    refetchInterval: CONVERSATION_REFRESH_MS,
    refetchIntervalInBackground: false,
  });
}

/** The loaded pages as one log, oldest first, each message once. */
export function conversationLog(pages: { messages: ChatEntry[] }[]): ChatEntry[] {
  const seen = new Map<string, ChatEntry>();
  for (const page of [...pages].reverse()) for (const m of page.messages) seen.set(m.id, m);
  // By time, not by text: RFC 3339 fractions vary in length. Ties go by id (UUIDv7, time-ordered).
  return [...seen.values()].sort(
    (a, b) => Date.parse(a.created_at) - Date.parse(b.created_at) || a.id.localeCompare(b.id)
  );
}

/** Marks the agent's newest messages read; the counts and the list follow. */
export function useMarkRead() {
  const client = useQueryClient();
  return useMutation({
    mutationFn: async (agent: string) =>
      unwrap(
        await api.POST("/v1/operator/chats/agents/{id}/read", {
          params: { path: { id: agent } },
          body: {},
        })
      ),
    onSuccess: ({ read }) =>
      read > 0
        ? Promise.all([
            client.invalidateQueries({ queryKey: queryKeys.stats() }),
            client.invalidateQueries({ queryKey: queryKeys.chatAgents() }),
          ])
        : undefined,
  });
}

export interface ChatSend {
  agent: string;
  body: string;
  /** The agent's message a quick reply answers (and archives). */
  replyTo?: string;
}

async function send({ agent, body, replyTo }: ChatSend) {
  return unwrap(
    await api.POST("/v1/operator/messages", {
      body: {
        to: `agent:${agent}`,
        body,
        subject: null,
        importance: null,
        reply_to: replyTo ?? null,
      },
    })
  );
}

/**
 * Sends your message to the agent (every session reads it; an idle one is woken). The
 * Composer shows a failure in place, so this has no toast.
 */
export function useSendChat() {
  const client = useQueryClient();
  return useMutation({
    mutationFn: send,
    onSettled: () => client.invalidateQueries({ queryKey: queryKeys.chats() }),
  });
}

/** Sends a quick reply, answering (and archiving) the agent's question; a toast says how it went. */
export function useQuickReply() {
  return useMutationToast({
    run: send,
    success: "Reply sent",
    failure: "Could not send the reply",
    invalidates: [queryKeys.chats()],
  });
}
