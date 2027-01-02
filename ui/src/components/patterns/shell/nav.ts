// The top bar's sections, as the classic bar lists them (src/ui/components/shell.rs,
// NAV_ITEMS and GO_KEYS): the same labels, addresses and `g` keys.

export type NavGroup = "primary" | "insights" | "admin";

export interface NavLink {
  label: string;
  href: string;
  group: NavGroup;
  /** The key after `g` that opens it. */
  key?: string;
}

export const NAV: NavLink[] = [
  { label: "Home", href: "/ui/", group: "primary", key: "h" },
  { label: "Needs you", href: "/ui/needs", group: "primary", key: "n" },
  { label: "Board", href: "/ui/board", group: "primary", key: "b" },
  { label: "Backlog", href: "/ui/backlog", group: "primary", key: "l" },
  { label: "Activity", href: "/ui/activity", group: "primary", key: "a" },
  { label: "Chat", href: "/ui/chat", group: "primary", key: "c" },
  { label: "Usage", href: "/ui/usage", group: "insights", key: "u" },
  { label: "Metrics", href: "/ui/metrics", group: "insights", key: "m" },
  { label: "Engine", href: "/ui/engine", group: "insights", key: "e" },
  { label: "Projects", href: "/ui/projects", group: "admin", key: "p" },
  { label: "Fleet", href: "/ui/fleet", group: "admin" },
  { label: "Tokens", href: "/ui/tokens", group: "admin", key: "t" },
  { label: "Settings", href: "/ui/settings", group: "admin", key: "s" },
  { label: "Approve a code", href: "/ui/connect", group: "admin" },
];

export const GROUP_LABEL: Record<Exclude<NavGroup, "primary">, string> = {
  insights: "Insights",
  admin: "Admin",
};

const trim = (p: string) => p.replace(/\/+$/, "");

/** Whether `link` is the section `path` sits in (`/ui/board/queue` is in Board). */
export function isCurrent(link: NavLink, path: string): boolean {
  const here = trim(path);
  const href = trim(link.href);
  return href === "/ui" ? here === "/ui" : here === href || here.startsWith(`${href}/`);
}

/** The link a `g` key opens. */
export function goKey(key: string): NavLink | undefined {
  return NAV.find((l) => l.key === key);
}
