import { CSPProvider } from "@base-ui/react/csp-provider";
import { QueryClientProvider } from "@tanstack/react-query";
import { useState } from "react";
import { createQueryClient } from "@/api/query";
import { EmptyState } from "@/components/patterns/empty-state";
import { PageHead } from "@/components/patterns/page-head";
import { Shell } from "@/components/patterns/shell";
import { ToastProvider } from "@/components/ui/toast";
import { TooltipProvider } from "@/components/ui/tooltip";
import { Gallery } from "@/dev/gallery/gallery";

function Page({ path }: { path: string }) {
  if (path.replace(/\/$/, "") === "/ui/dev/gallery") return <Gallery />;
  return (
    <Shell>
      <PageHead title="Axle" meta="The React UI has no pages yet." />
      <EmptyState
        title="Nothing migrated yet"
        body="The first page arrives in step 0b. The component gallery shows every part so far."
        action={
          <a className="font-semibold text-accent-text underline" href="/ui/dev/gallery">
            Open the component gallery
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
            <Page path={path} />
          </ToastProvider>
        </TooltipProvider>
      </QueryClientProvider>
    </CSPProvider>
  );
}
