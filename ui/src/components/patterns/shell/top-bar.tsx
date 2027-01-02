import { useState } from "react";
import { logOut, canLogOut } from "@/api/shell";
import { Button } from "@/components/ui/button";
import { Sheet } from "@/components/ui/dialog";
import { DropdownMenu, type MenuAction } from "@/components/ui/dropdown-menu";
import { cn } from "@/lib/utils";
import { Counters, type Counts } from "./counters";
import { useDisplay } from "./display";
import { GROUP_LABEL, NAV, isCurrent, type NavLink } from "./nav";
import { ScopePicker, type ScopeProject } from "./scope-picker";

const onBar = "text-bar-text hover:not-data-disabled:bg-bar-field";

/** A tab's count, quiet (never the alert colour) for Backlog. */
function tabCount(link: NavLink, c: Counts | null): number | null {
  if (!c) return null;
  if (link.href === "/ui/needs") return c.need;
  if (link.href === "/ui/backlog") return c.backlog;
  if (link.href === "/ui/chat") return c.unread;
  return null;
}

function Tab({ link, path, count }: { link: NavLink; path: string; count: number | null }) {
  const current = isCurrent(link, path);
  return (
    <a
      href={link.href}
      {...(current ? { "aria-current": "page" as const } : {})}
      className={cn(
        "flex h-11 items-center gap-xs border-b-2 px-sm text-body whitespace-nowrap",
        current
          ? "border-brand-orange font-semibold text-bar-text"
          : "border-transparent text-bar-muted hover:text-bar-text"
      )}
    >
      {link.label}
      {count ? (
        <>
          {" "}
          <span className="text-meta tabular-nums">{count}</span>
        </>
      ) : null}
    </a>
  );
}

export interface TopBarProps {
  path: string;
  counts: Counts | null;
  countsFailed: boolean;
  projects: ScopeProject[];
  /** `⌘` on a Mac, `Ctrl` elsewhere. */
  mod: string;
  onPalette: () => void;
  onHelp: () => void;
}

/**
 * The navy bar on every React page. From 1024px: the logo, the scope, the sections with
 * their counts, More, Search or jump, the counts and Display. Below: the logo, Search and
 * Menu (a sheet with the scope, every section, Display and Log out), with the counts in a
 * second row that always stays.
 */
export function TopBar({
  path,
  counts: c,
  countsFailed,
  projects,
  mod,
  onPalette,
  onHelp,
}: TopBarProps) {
  const [menu, setMenu] = useState(false);
  const display = useDisplay();
  const primary = NAV.filter((l) => l.group === "primary");
  const more = (["insights", "admin"] as const).map((g) => ({
    label: GROUP_LABEL[g],
    actions: NAV.filter((l) => l.group === g).map<MenuAction>((l) => ({
      label: l.label,
      href: l.href,
      current: isCurrent(l, path),
    })),
  }));
  const moreCurrent = NAV.find((l) => l.group !== "primary" && isCurrent(l, path));
  const extra: MenuAction[] = [
    { label: "Keyboard shortcuts", onSelect: onHelp },
    ...(canLogOut() ? [{ label: "Log out", onSelect: () => logOut() }] : []),
  ];
  const search = (
    <Button variant="ghost" className={onBar} onClick={onPalette} aria-haspopup="dialog">
      Search or jump
      <kbd className="hidden rounded-sm border border-bar-rule px-xs font-mono text-meta text-bar-muted sm:inline">
        {mod} K
      </kbd>
    </Button>
  );
  return (
    <header className="bg-bar text-bar-text">
      <div className="mx-auto flex h-11 max-w-[1440px] items-center gap-sm px-md">
        <a href="/ui/" className="font-display text-emphasis text-bar-text">
          axle
        </a>
        <ScopePicker projects={projects} className="hidden max-w-64 lg:inline-flex" />
        <nav aria-label="Sections" className="hidden items-center lg:flex">
          {primary.map((l) => (
            <Tab key={l.href} link={l} path={path} count={tabCount(l, c)} />
          ))}
          <DropdownMenu
            trigger={
              <Button
                variant="ghost"
                className={cn(onBar, moreCurrent && "font-semibold")}
                {...(moreCurrent ? { "aria-current": "page" as const } : {})}
              >
                {moreCurrent ? `More: ${moreCurrent.label}` : "More"}
              </Button>
            }
            groups={more}
            actions={extra}
          />
        </nav>
        <div className="flex-1" />
        {search}
        <Counters value={c} failed={countsFailed} className="hidden lg:flex" />
        <div className="hidden lg:block">
          <DropdownMenu
            align="end"
            trigger={
              <Button variant="ghost" className={onBar}>
                Display
              </Button>
            }
            actions={display.actions}
          />
        </div>
        <Button
          variant="ghost"
          className={cn(onBar, "lg:hidden")}
          onClick={() => setMenu(true)}
          aria-haspopup="dialog"
        >
          Menu
        </Button>
      </div>
      <div className="border-t border-bar-rule px-md py-xs lg:hidden">
        <Counters value={c} failed={countsFailed} />
      </div>
      <Sheet open={menu} onOpenChange={setMenu} title="Menu">
        <ScopePicker projects={projects} tone="page" className="w-full" />
        <nav aria-label="Sections" className="flex flex-col gap-md">
          {(["primary", "insights", "admin"] as const).map((g) => (
            <div key={g} className="flex flex-col">
              {g === "primary" ? null : (
                <h3 className="px-sm py-xs text-label text-muted uppercase">{GROUP_LABEL[g]}</h3>
              )}
              {NAV.filter((l) => l.group === g).map((l) => {
                const n = tabCount(l, c);
                const current = isCurrent(l, path);
                return (
                  <a
                    key={l.href}
                    href={l.href}
                    {...(current ? { "aria-current": "page" as const } : {})}
                    className={cn(
                      "flex min-h-11 items-center justify-between rounded-sm px-sm text-body hover:bg-surface-2",
                      current && "font-semibold underline decoration-brand-orange decoration-2"
                    )}
                  >
                    {l.label}
                    {n ? (
                      <>
                        {" "}
                        <span className="text-meta text-muted tabular-nums">{n}</span>
                      </>
                    ) : null}
                  </a>
                );
              })}
            </div>
          ))}
        </nav>
        <div className="flex flex-col gap-sm">
          <h3 className="text-label text-muted uppercase">Display: {display.label}</h3>
          {display.actions.map((a) => (
            <Button key={a.label} className="justify-start" onClick={a.onSelect}>
              {a.label}
            </Button>
          ))}
          {extra.map((a) => (
            <Button
              key={a.label}
              className="justify-start"
              onClick={() => {
                setMenu(false);
                a.onSelect?.();
              }}
            >
              {a.label}
            </Button>
          ))}
        </div>
      </Sheet>
    </header>
  );
}
