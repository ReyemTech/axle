import { screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { api } from "@/api/client";
import { ScopeProvider } from "@/app/scope";
import { json, renderApp, shellData } from "@/test/render";
import { Shell } from "./shell";

const PROJECTS = [
  { id: "p1", key: "github.com/acme/api", display_name: "api", hidden: false },
  { id: "p2", key: "github.com/other/api", display_name: "api", hidden: false },
  { id: "p3", key: "github.com/acme/old", display_name: "old", hidden: true },
];

function serve(signedIn = true) {
  return vi.spyOn(api, "GET").mockImplementation(((path: string) => {
    if (!signedIn)
      return Promise.resolve({ error: { error: "Not signed in" }, response: json({}, 401) });
    if (path === "/v1/operator/projects")
      return Promise.resolve({ data: { projects: PROJECTS }, response: json({}) });
    if (path === "/v1/operator/tasks")
      return Promise.resolve({
        data: {
          tasks: [
            { id: "0192aaaa-bbbb-7ccc-8ddd-0000deadbeef", title: "Fix login", status: "open" },
          ],
        },
        response: json({}),
      });
    return Promise.resolve(shellData(path) ?? { data: {}, response: json({}) });
  }) as never);
}

function meta(name: string, content: string) {
  const m = document.createElement("meta");
  m.name = name;
  m.content = content;
  document.head.append(m);
}

function shell(nav = vi.fn(), path = "/ui/usage") {
  renderApp(
    <ScopeProvider>
      <Shell path={path} onNavigate={nav}>
        page body
      </Shell>
    </ScopeProvider>
  );
  return nav;
}

beforeEach(() => {
  document.head.innerHTML = "";
  document.documentElement.removeAttribute("data-theme");
  document.documentElement.dataset.density = "comfortable";
});

afterEach(() => {
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

describe("Shell", () => {
  it("frames the page under the bar, with the counts in words", async () => {
    serve();
    shell();
    expect(screen.getByRole("main")).toHaveTextContent("page body");
    const counts = (await screen.findAllByRole("list", { name: "Counts for every project" }))[0];
    if (!counts) throw new Error("no counts");
    expect(within(counts).getByRole("link", { name: "3 need you" })).toHaveAttribute(
      "href",
      "/ui/needs"
    );
    expect(within(counts).getByRole("link", { name: "2 blocked" })).toHaveAttribute(
      "href",
      "/ui/board"
    );
    expect(within(counts).getByRole("link", { name: "0 unread" })).toHaveAttribute(
      "href",
      "/ui/chat"
    );
    const nav = screen.getByRole("navigation", { name: "Sections" });
    expect(within(nav).getByRole("link", { name: "Needs you 3" })).toBeInTheDocument();
    expect(within(nav).getByRole("link", { name: "Backlog 1" })).toBeInTheDocument();
    expect(within(nav).getByRole("button", { name: "More: Usage" })).toBeInTheDocument();
  });

  it("marks the current section and opens More with its groups and links", async () => {
    serve();
    const u = userEvent.setup();
    shell(vi.fn(), "/ui/board/queue");
    const nav = screen.getByRole("navigation", { name: "Sections" });
    expect(within(nav).getByRole("link", { name: "Board" })).toHaveAttribute(
      "aria-current",
      "page"
    );
    await u.click(within(nav).getByRole("button", { name: "More" }));
    const menu = await screen.findByRole("menu");
    expect(within(menu).getByText("Insights")).toBeInTheDocument();
    expect(within(menu).getByRole("menuitem", { name: "Usage" })).toHaveAttribute(
      "href",
      "/ui/usage"
    );
    // No sign-in (no axl-logout meta): no Log out.
    expect(within(menu).queryByRole("menuitem", { name: "Log out" })).toBeNull();
  });

  it("says so instead of the page when it is not signed in", async () => {
    serve(false);
    shell();
    expect(
      await screen.findByRole("heading", { level: 1, name: "Not signed in" })
    ).toBeInTheDocument();
    expect(screen.getByText(/This preview has no operator token/)).toBeInTheDocument();
    expect(screen.queryByText("page body")).toBeNull();
    expect(screen.getAllByText("Counts unavailable").length).toBeGreaterThan(0);
  });

  it("links to the login page when the server's session ended", async () => {
    meta("csrf-token", "tok");
    serve(false);
    shell();
    expect(await screen.findByRole("link", { name: "Sign in" })).toHaveAttribute(
      "href",
      "/ui/login"
    );
  });
});

describe("the palette", () => {
  it("opens on Ctrl K, goes to a page with Enter and closes with Esc", async () => {
    serve();
    const u = userEvent.setup();
    const nav = shell();
    await u.keyboard("{Control>}k{/Control}");
    const dialog = await screen.findByRole("dialog", { name: "Search or jump" });
    const field = within(dialog).getByRole("combobox");
    expect(field).toHaveFocus();
    await u.type(field, "setti");
    expect(within(dialog).getByRole("option", { name: /Settings/ })).toBeInTheDocument();
    await u.keyboard("{Enter}");
    expect(nav).toHaveBeenCalledWith("/ui/settings");
    await u.keyboard("{Control>}k{/Control}");
    await screen.findByRole("dialog", { name: "Search or jump" });
    await u.keyboard("{Escape}");
    expect(screen.queryByRole("dialog", { name: "Search or jump" })).toBeNull();
  });

  it("finds tasks by title and switches the scope", async () => {
    meta("csrf-token", "tok");
    const get = serve();
    const send = vi.fn().mockResolvedValue({ type: "opaqueredirect", ok: false, status: 0 });
    vi.stubGlobal("fetch", send);
    const u = userEvent.setup();
    const nav = shell();
    await u.click(screen.getByRole("button", { name: /Search or jump/ }));
    const dialog = await screen.findByRole("dialog", { name: "Search or jump" });
    const field = within(dialog).getByRole("combobox");
    await u.type(field, "fix");
    await u.click(await within(dialog).findByRole("option", { name: /Fix login/ }));
    expect(get).toHaveBeenCalledWith(
      "/v1/operator/tasks",
      expect.objectContaining({ params: { query: { title: "fix", limit: 8 } } })
    );
    expect(nav).toHaveBeenCalledWith("/ui/tasks/0192aaaa-bbbb-7ccc-8ddd-0000deadbeef");
    await u.click(screen.getByRole("button", { name: /Search or jump/ }));
    const again = await screen.findByRole("dialog", { name: "Search or jump" });
    await u.type(within(again).getByRole("combobox"), "other");
    await u.click(within(again).getByRole("option", { name: /other › api/ }));
    expect(send).toHaveBeenCalledWith(
      "/ui/scope",
      expect.objectContaining({ method: "POST", body: "project=p2" })
    );
    expect(await screen.findAllByRole("button", { name: "Scope: other › api" })).not.toHaveLength(
      0
    );
  });
});

describe("the keys", () => {
  it("g then a key goes to its page, ? lists them, typing in a field does neither", async () => {
    serve();
    const u = userEvent.setup();
    const nav = shell();
    await u.keyboard("gb");
    expect(nav).toHaveBeenCalledWith("/ui/board");
    await u.keyboard("gu");
    expect(nav).toHaveBeenCalledTimes(1); // Usage is this page.
    await u.keyboard("?");
    const help = await screen.findByRole("dialog", { name: "Keyboard shortcuts" });
    expect(within(help).getByText("Tokens")).toBeInTheDocument();
    await u.keyboard("gn"); // A dialog is open: the keys wait.
    expect(nav).toHaveBeenCalledTimes(1);
  });
});

describe("the scope and Display", () => {
  it("opens the project list, hides hidden projects and starts at All projects", async () => {
    serve();
    const u = userEvent.setup();
    shell();
    const [button] = await screen.findAllByRole("button", { name: "Scope: All projects" });
    if (!button) throw new Error("no scope button");
    await u.click(button);
    const dialog = await screen.findByRole("dialog", { name: "Project scope" });
    expect(within(dialog).getByRole("option", { name: "All projects" })).toBeInTheDocument();
    expect(within(dialog).getByRole("option", { name: /acme › api/ })).toBeInTheDocument();
    expect(within(dialog).queryByRole("option", { name: /old/ })).toBeNull();
    await u.type(within(dialog).getByRole("combobox"), "zzz");
    expect(within(dialog).getByText("No project matches.")).toBeInTheDocument();
  });

  it("offers only the switches that change something, and applies them", async () => {
    serve();
    const post = vi
      .spyOn(api, "POST")
      .mockResolvedValue({ data: { changed: true }, response: json({}) } as never);
    const u = userEvent.setup();
    shell();
    await u.click(screen.getByRole("button", { name: "Display" }));
    const menu = await screen.findByRole("menu");
    expect(within(menu).queryByRole("menuitem", { name: "Follow the system theme" })).toBeNull();
    await u.click(within(menu).getByRole("menuitem", { name: "Use the dark theme" }));
    expect(document.documentElement.dataset.theme).toBe("dark");
    expect(post).toHaveBeenCalledWith("/v1/operator/settings/set", {
      body: { key: "ui.theme", value: "dark", project: null },
    });
    await u.click(screen.getByRole("button", { name: "Display" }));
    await u.click(await screen.findByRole("menuitem", { name: "Use compact density" }));
    expect(document.documentElement.dataset.density).toBe("compact");
  });

  it("puts the theme back when the setting could not be saved", async () => {
    serve();
    vi.spyOn(api, "POST").mockResolvedValue({
      error: { error: "read-only" },
      response: json({}, 405),
    } as never);
    const u = userEvent.setup();
    shell();
    await u.click(screen.getByRole("button", { name: "Display" }));
    await u.click(await screen.findByRole("menuitem", { name: "Use the light theme" }));
    expect(await screen.findByText("Could not save the theme")).toBeInTheDocument();
    expect(document.documentElement.dataset.theme).toBeUndefined();
  });

  it("the phone menu lists the scope, every section, Display and Log out", async () => {
    meta("axl-logout", "1");
    meta("csrf-token", "tok");
    serve();
    const submit = vi.spyOn(HTMLFormElement.prototype, "submit").mockReturnValue(undefined);
    const u = userEvent.setup();
    shell();
    await u.click(screen.getByRole("button", { name: "Menu" }));
    const sheet = await screen.findByRole("dialog", { name: "Menu" });
    expect(within(sheet).getByRole("button", { name: "Scope: All projects" })).toBeVisible();
    expect(within(sheet).getByRole("link", { name: "Approve a code" })).toBeInTheDocument();
    expect(within(sheet).getByRole("link", { name: "Usage" })).toHaveAttribute(
      "aria-current",
      "page"
    );
    await u.click(within(sheet).getByRole("button", { name: "Log out" }));
    expect(submit).toHaveBeenCalledOnce();
    const form = document.querySelector<HTMLFormElement>('form[action="/ui/logout"]');
    expect(form?.method).toBe("post");
    expect(new FormData(form ?? undefined).get("csrf")).toBe("tok");
  });
});
