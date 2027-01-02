import { describe, expect, it } from "vitest";
import { counts } from "./counters";
import { currentDisplay } from "./display";
import { NAV, goKey, isCurrent } from "./nav";
import { paletteGroups, paletteTarget, shortId } from "./palette";
import { scopeGroups } from "./scope-picker";
import { modKey } from "./shell";

function link(href: string) {
  const l = NAV.find((n) => n.href === href);
  if (!l) throw new Error(`no ${href}`);
  return l;
}
const labels = (g: { items: { label: string }[] }[]) => g.map((x) => x.items.map((i) => i.label));

describe("nav", () => {
  it("knows the current section, Home only at /ui/", () => {
    expect(isCurrent(link("/ui/"), "/ui")).toBe(true);
    expect(isCurrent(link("/ui/"), "/ui/usage")).toBe(false);
    expect(isCurrent(link("/ui/board"), "/ui/board/queue")).toBe(true);
    expect(isCurrent(link("/ui/board"), "/ui/boardx")).toBe(false);
    expect(goKey("c")?.label).toBe("Chat");
    expect(goKey("z")).toBeUndefined();
  });
});

describe("counts", () => {
  it("waits for both reads, then counts needs, blocked, unread and backlog", () => {
    expect(counts(undefined, { needs: [] })).toBeNull();
    expect(counts({ tasks: {}, unread: 4 }, { needs: [1, 2] })).toEqual({
      need: 2,
      blocked: 0,
      unread: 4,
      backlog: 0,
    });
  });
});

describe("the palette's lists", () => {
  const projects = [
    { id: "p1", key: "github.com/acme/api", display_name: "api" },
    { id: "p2", key: "github.com/acme/web", display_name: "web", hidden: true },
  ];

  it("shows every page and no scopes before typing", () => {
    const [pages, scopes, tasks] = paletteGroups("", projects, []);
    expect(pages?.items).toHaveLength(NAV.length);
    expect(pages?.items[0]).toMatchObject({ value: "page:/ui/", hint: "g h" });
    expect(scopes?.items).toEqual([]);
    expect(tasks?.items).toEqual([]);
  });

  it("matches pages and scopes by words, a short id and found tasks", () => {
    expect(labels(paletteGroups("acme", projects, []))).toEqual([[], ["acme › api"], []]);
    expect(labels(paletteGroups("all proj", projects, []))[1]).toEqual(["All projects"]);
    const g = paletteGroups("axl-DEADBEEF", projects, [
      { id: "0192aaaa-bbbb-7ccc-8ddd-0000deadbeef", title: "Fix", status: "open" },
    ]);
    expect(g[2]?.items).toEqual([
      { value: "search:axl-deadbeef", label: "Find task axl-deadbeef" },
      {
        value: "task:0192aaaa-bbbb-7ccc-8ddd-0000deadbeef",
        label: "Fix",
        hint: "axl-deadbeef · open",
      },
    ]);
  });

  it("turns a choice into an address or a scope", () => {
    expect(paletteTarget("page:/ui/board")).toEqual({ href: "/ui/board" });
    expect(paletteTarget("scope:")).toEqual({ scope: null });
    expect(paletteTarget("scope:p1")).toEqual({ scope: "p1" });
    expect(paletteTarget("task:abc")).toEqual({ href: "/ui/tasks/abc" });
    expect(paletteTarget("search:axl-1")).toEqual({ href: "/ui/search?q=axl-1" });
    expect(shortId("0192AAAA-bbbb-7ccc-8ddd-0000DEADBEEF")).toBe("axl-deadbeef");
  });
});

describe("scopeGroups", () => {
  it("puts All projects first and keeps a hidden project only while it is the scope", () => {
    const projects = [
      { id: "p1", key: "github.com/acme/api" },
      { id: "p2", key: "github.com/acme/web", hidden: true },
    ];
    expect(scopeGroups(projects, null).map((g) => g.label)).toEqual(["Scope", "Projects"]);
    expect(labels(scopeGroups(projects, null))).toEqual([["All projects"], ["acme › api"]]);
    expect(scopeGroups(projects, "p2")[1]?.items.map((o) => o.value)).toEqual(["p1", "p2"]);
  });
});

describe("display and keys", () => {
  it("reads the theme and density the server put on <html>", () => {
    const root = document.createElement("html");
    expect(currentDisplay(root)).toEqual({ theme: "system", density: "comfortable" });
    root.dataset.theme = "dark";
    root.dataset.density = "compact";
    expect(currentDisplay(root)).toEqual({ theme: "dark", density: "compact" });
    expect(modKey("Macintosh")).toBe("⌘");
    expect(modKey("Windows")).toBe("Ctrl");
  });
});
