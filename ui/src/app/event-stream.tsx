import { useQueryClient } from "@tanstack/react-query";
import { createContext, useContext, useEffect, useState, type ReactNode } from "react";
import { ApiError, LOGIN, api, csrfToken, unwrap } from "@/api/client";
import { queryKeys } from "@/api/queryKeys";
import { batcher, invalidationsFor, type PublicEvent } from "./events";

/** `off`: no stream (no EventSource, or signed out); the rest say how live the page is. */
export type StreamState = "off" | "connecting" | "live" | "reconnecting";

const StreamContext = createContext<StreamState>("off");

/** How live the page is, for the top bar's line. */
export function useStreamState(): StreamState {
  return useContext(StreamContext);
}

export const EVENTS_URL = "/ui/api/v1/operator/events";

/** Whether the session is gone: `me` answers 401 (the client maps the login redirect to it). */
async function signedOut(): Promise<boolean> {
  try {
    unwrap(await api.GET("/v1/operator/me"));
    return false;
  } catch (e) {
    return e instanceof ApiError && e.status === 401;
  }
}

/** Served by axl (the shell's CSRF meta), a lost session goes to the login page. */
function toLogin() {
  if (csrfToken() !== null) window.location.assign(LOGIN);
}

/**
 * One event stream for the tab (`/ui/api/v1/operator/events`): each event invalidates the
 * queries it names, batched at 250 ms. The browser reconnects by itself and resends
 * `Last-Event-ID`; when the stream is refused it reconnects with backoff (1 s doubling to
 * 30 s). Every reconnect re-reads everything, since events may have been missed. When the
 * session is gone (logout) it stops and goes to the login page.
 */
export function EventStreamProvider({
  children,
  url = EVENTS_URL,
  onSignedOut = toLogin,
}: {
  children: ReactNode;
  url?: string;
  onSignedOut?: () => void;
}) {
  const client = useQueryClient();
  const [state, setState] = useState<StreamState>(
    typeof EventSource === "undefined" ? "off" : "connecting"
  );
  useEffect(() => {
    if (typeof EventSource === "undefined") return;
    const batch = batcher((keys) => {
      for (const queryKey of keys) void client.invalidateQueries({ queryKey });
    });
    let source: EventSource | null = null;
    let retry: ReturnType<typeof setTimeout> | null = null;
    let failures = 0;
    let opened = false;
    let stopped = false;
    const connect = () => {
      source = new EventSource(url);
      source.onopen = () => {
        if (opened) batch.add([queryKeys.all]);
        opened = true;
        failures = 0;
        setState("live");
      };
      source.onmessage = (e: MessageEvent<string>) => {
        try {
          batch.add(invalidationsFor(JSON.parse(e.data) as PublicEvent));
        } catch {
          // Not JSON: nothing to invalidate.
        }
      };
      source.addEventListener("reset", () => batch.add([queryKeys.all]));
      source.onerror = () => {
        if (source?.readyState !== EventSource.CLOSED) {
          setState("reconnecting");
          return;
        }
        source.close();
        setState("reconnecting");
        void signedOut().then((out) => {
          if (stopped) return;
          if (out) {
            stopped = true;
            setState("off");
            onSignedOut();
            return;
          }
          retry = setTimeout(connect, Math.min(30_000, 1000 * 2 ** failures));
          failures += 1;
        });
      };
    };
    connect();
    return () => {
      stopped = true;
      source?.close();
      if (retry !== null) clearTimeout(retry);
      batch.cancel();
    };
  }, [client, url, onSignedOut]);
  return <StreamContext.Provider value={state}>{children}</StreamContext.Provider>;
}
