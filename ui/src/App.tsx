import { CSPProvider } from "@base-ui/react/csp-provider";
import { QueryClientProvider } from "@tanstack/react-query";
import { lazy, Suspense, useState } from "react";
import { createQueryClient } from "@/api/query";
import { EventStreamProvider } from "@/app/event-stream";
import { ScopeProvider } from "@/app/scope";
import { EmptyState } from "@/components/patterns/empty-state";
import { PageHead } from "@/components/patterns/page-head";
import { Shell } from "@/components/patterns/shell";
import { ToastProvider } from "@/components/ui/toast";
import { TooltipProvider } from "@/components/ui/tooltip";
import { BacklogPage } from "@/pages/backlog/backlog-page";
import { ChatPage } from "@/pages/chat/chat-page";
import { TaskPage } from "@/pages/task/task-page";
import { NeedsPage } from "@/pages/needs/needs-page";
import { UsagePage } from "@/pages/usage/usage-page";

// The gallery is a development page: in the dev server, the tests and a VITE_GALLERY=1 build
// (the preview, Playwright) only, so the production bundle does not carry it.
const GALLERY = import.meta.env.DEV || import.meta.env.VITE_GALLERY === "1";
const Gallery = GALLERY
  ? lazy(async () => ({ default: (await import("@/dev/gallery/gallery")).Gallery }))
  : null;

function Page({ path }: { path: string }) {
  const route = path.replace(/\/$/, "");
  if (route === "/ui/dev/gallery" && Gallery)
    return (
      <Suspense
        fallback={
          <p className="p-lg text-body text-muted" role="status">
            Loading the gallery…
          </p>
        }
      >
        <Gallery />
      </Suspense>
    );
  if (route === "/ui/usage") return <UsagePage />;
  if (route === "/ui/backlog") return <BacklogPage />;
  if (route === "/ui/chat" || route.startsWith("/ui/chat/")) return <ChatPage />;
  const task = /^\/ui\/tasks\/([0-9a-fA-F-]{36})$/.exec(route);
  if (task?.[1]) return <TaskPage key={task[1]} id={task[1]} />;
  if (route === "/ui/needs") return <NeedsPage />;
  return (
    <Shell>
      <PageHead title="Axle" meta="The React UI has four pages so far." />
      <EmptyState
        title="This page is not in the React UI yet"
        body="Usage, Chat, Backlog, Needs you and the task pages are the pages it has taken over."
        action={
          <a className="font-semibold text-accent-text underline" href="/ui/usage">
            Open Usage
          </a>
        }
      />
    </Shell>
  );
}

export function App({ path = window.location.pathname }: { path?: string }) {
  const [client] = useState(createQueryClient);
  // No Base UI part may add a <style> element: the page CSP is style-src 'self'.
  return (
    <CSPProvider disableStyleElements>
      <QueryClientProvider client={client}>
        <TooltipProvider>
          <ToastProvider>
            <ScopeProvider>
              <EventStreamProvider>
                <Page path={path} />
              </EventStreamProvider>
            </ScopeProvider>
          </ToastProvider>
        </TooltipProvider>
      </QueryClientProvider>
    </CSPProvider>
  );
}
