import { QueryClientProvider } from "@tanstack/react-query";
import { render } from "@testing-library/react";
import type { ReactElement } from "react";
import { createQueryClient } from "@/api/query";
import { ToastProvider } from "@/components/ui/toast";
import { TooltipProvider } from "@/components/ui/tooltip";

/** Renders inside the app's providers, with a fresh query client. */
export function renderApp(ui: ReactElement) {
  const client = createQueryClient();
  return {
    client,
    ...render(
      <QueryClientProvider client={client}>
        <TooltipProvider>
          <ToastProvider>{ui}</ToastProvider>
        </TooltipProvider>
      </QueryClientProvider>
    ),
  };
}

export function json(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "Content-Type": "application/json" },
  });
}

/** The shell's own reads (who, counts), for a GET mock that serves a page's data too. */
export function shellData(path: string): { data: unknown; response: Response } | undefined {
  const data: Record<string, unknown> = {
    "/v1/operator/me": {
      token_id: "t",
      label: "web UI",
      role: "owner",
      scope: { id: "s", name: "default" },
    },
    "/v1/operator/stats": { tasks: { blocked: 2, backlog: 1 }, unread: 0 },
    "/v1/operator/needs": { needs: [{}, {}, {}] },
  };
  return path in data ? { data: data[path], response: json({}) } : undefined;
}

/** The shell's reads plus one project, `p1` (`github.com/acme/api`), for pages that name it. */
export function withProjects(path: string): { data: unknown; response: Response } | undefined {
  if (path === "/v1/operator/projects")
    return {
      data: {
        projects: [{ id: "p1", key: "github.com/acme/api", display_name: "api", hidden: false }],
      },
      response: json({}),
    };
  return shellData(path);
}
