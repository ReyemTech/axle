import { useState, type ReactNode } from "react";
import { ApiError, LOGIN, csrfToken } from "@/api/client";
import { useMe, useNeeds, useStats } from "@/api/shell";
import { useProjects } from "@/api/usage";
import { useStreamState } from "@/app/event-stream";
import { EmptyState } from "../empty-state";
import { PageHead } from "../page-head";
import { counts } from "./counters";
import { KeysHelp } from "./keys-help";
import { Palette } from "./palette";
import { useShortcuts } from "./shortcuts";
import { TopBar } from "./top-bar";

/** `⌘` on Apple devices, `Ctrl` elsewhere, for the shortcut labels. */
export function modKey(platform: string = navigator.userAgent): string {
  return /Mac|iPhone|iPad/.test(platform) ? "⌘" : "Ctrl";
}

/** What a page that cannot read anything shows: no session, or a preview without a token. */
function SignedOut() {
  const served = csrfToken() !== null;
  return (
    <>
      <PageHead
        title="Not signed in"
        meta={
          served
            ? "Your session ended, so this page cannot read anything."
            : "This preview has no operator token, so the server answers every read with 401."
        }
      />
      <EmptyState
        title="No data without a sign-in"
        body={
          served
            ? "Sign in again to see your projects, tasks and counts."
            : "Mint an operator token and restart the preview, as docs/web-ui.md says under “React UI preview”. The pages and their layout still work."
        }
        action={
          served ? (
            <a className="font-semibold text-accent-text underline" href={LOGIN}>
              Sign in
            </a>
          ) : undefined
        }
      />
    </>
  );
}

/**
 * The app frame every React page uses: the top bar (scope, sections, counts, Display,
 * Search or jump), the page, the palette and the shortcut list, and the keys that open them.
 * Without a session the page's place says so instead of showing errors.
 */
export function Shell({
  children,
  path = window.location.pathname,
  onNavigate = (href: string) => window.location.assign(href),
}: {
  children: ReactNode;
  path?: string;
  /** Opens another page (a full load: most pages are still classic). */
  onNavigate?: (href: string) => void;
}) {
  const me = useMe();
  const out = me.error instanceof ApiError && me.error.status === 401;
  const stats = useStats(me.isSuccess);
  const needs = useNeeds(me.isSuccess);
  const projects = useProjects();
  const stream = useStreamState();
  const [palette, setPalette] = useState(false);
  const [help, setHelp] = useState(false);
  const mod = modKey();
  const go = (href: string) => {
    if (href !== path) onNavigate(href);
  };
  useShortcuts({ palette: () => setPalette(true), help: () => setHelp(true), go });
  const list = projects.data?.projects ?? [];
  return (
    <div className="min-h-screen bg-ground text-ink">
      <TopBar
        path={path}
        counts={counts(stats.data, needs.data)}
        countsFailed={out || stats.isError || needs.isError}
        projects={list}
        mod={mod}
        onPalette={() => setPalette(true)}
        onHelp={() => setHelp(true)}
      />
      {stream === "reconnecting" ? (
        <p role="status" className="bg-warn-soft px-md py-xs text-meta text-warn">
          Live updates paused: reconnecting. The page shows what it last read.
        </p>
      ) : null}
      <main className="@container mx-auto flex max-w-6xl flex-col gap-lg p-md sm:p-lg">
        {out ? <SignedOut /> : children}
      </main>
      <Palette open={palette} onOpenChange={setPalette} projects={list} go={go} />
      <KeysHelp open={help} onOpenChange={setHelp} mod={mod} />
    </div>
  );
}
