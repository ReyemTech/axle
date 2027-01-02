import { screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { api } from "@/api/client";
import { json, renderApp, shellData } from "@/test/render";
import { agentOf, ChatPage } from "./chat-page";

const peer = {
  id: "a1",
  project_id: "p1",
  host: "mac",
  harness: "claude-code",
  state: "waiting_on_you",
  queues: false,
  task: { id: "t1", short_id: "axl-0000abcd", title: "Fix the build" },
  last_seen: "2027-01-02T10:00:00Z",
};

const entry = (over: object) => ({
  subject: null,
  options: [],
  task: null,
  answers: null,
  settled: null,
  receipt: null,
  unread: false,
  ...over,
});

const conversation = {
  agent: peer,
  older: "m0",
  messages: [
    entry({
      id: "m1",
      direction: "to_agent",
      body: "hello",
      html: "<p>hello</p>",
      receipt: "delivered",
      created_at: "2027-01-02T09:00:00Z",
    }),
    entry({
      id: "m2",
      direction: "from_agent",
      body: "**Ship** it?",
      html: "<p><strong>Ship</strong> it?</p>",
      options: ["Yes", "No"],
      unread: true,
      created_at: "2027-01-02T09:05:00Z",
    }),
  ],
};

const older = {
  agent: peer,
  older: null,
  messages: [
    entry({
      id: "m0",
      direction: "from_agent",
      body: "earlier",
      html: "<p>earlier</p>",
      created_at: "2027-01-01T09:00:00Z",
    }),
  ],
};

function serve(failing = false) {
  const get = vi.spyOn(api, "GET").mockImplementation(((
    path: string,
    init: { params?: { query?: { before?: string } } }
  ) => {
    const shell = shellData(path);
    if (shell) return Promise.resolve(shell);
    if (path === "/v1/operator/projects")
      return Promise.resolve({
        data: { projects: [{ id: "p1", key: "github.com/acme/api", display_name: "api" }] },
        response: json({}),
      });
    if (failing) return Promise.resolve({ error: { error: "boom" }, response: json({}, 404) });
    if (path === "/v1/operator/chats/agents")
      return Promise.resolve({
        data: {
          agents: [
            {
              agent: peer,
              unread: 1,
              last: { direction: "from_agent", text: "Ship it?", at: "2027-01-02T09:05:00Z" },
            },
            {
              agent: {
                ...peer,
                id: "a2",
                project_id: null,
                host: "pc",
                state: "offline",
                task: null,
              },
              unread: 0,
              last: null,
            },
          ],
        },
        response: json({}),
      });
    return Promise.resolve({
      data: init.params?.query?.before ? older : conversation,
      response: json({}),
    });
  }) as unknown as typeof api.GET);
  const post = vi.spyOn(api, "POST").mockImplementation(((path: string) =>
    Promise.resolve({
      data: path.endsWith("/read") ? { read: 1 } : { id: "m3" },
      response: json({}),
    })) as unknown as typeof api.POST);
  return { get, post };
}

describe("ChatPage", () => {
  beforeEach(() => window.history.pushState(null, "", "/ui/chat"));
  afterEach(() => {
    vi.restoreAllMocks();
    window.localStorage.clear();
  });

  it("reads the agent from the URL", () => {
    expect(agentOf("/ui/chat")).toBeNull();
    expect(agentOf("/ui/chat/a1")).toBe("a1");
    expect(agentOf("/ui/chat/a1/")).toBe("a1");
    expect(agentOf("/ui/chat/a1/head")).toBeNull();
  });

  it("lists the agents, opens one, reads it and answers", async () => {
    const { post } = serve();
    renderApp(<ChatPage />);
    const list = await screen.findByRole("navigation", { name: "Chats" });
    const row = await within(list).findByRole("link", { name: /acme › api · mac · claude-code/ });
    expect(row).toHaveTextContent("waiting on you");
    expect(row).toHaveTextContent("1 unread");
    expect(row).toHaveTextContent("axl-0000abcd Fix the build");
    expect(within(list).getByRole("link", { name: /pc · claude-code/ })).toHaveTextContent(
      "offline"
    );

    // Search filters by name.
    await userEvent.type(within(list).getByRole("searchbox"), "pc");
    expect(within(list).queryByRole("link", { name: /acme/ })).toBeNull();
    await userEvent.clear(within(list).getByRole("searchbox"));
    await userEvent.type(within(list).getByRole("searchbox"), "nothing");
    expect(within(list).getByRole("status")).toHaveTextContent("No agent matches.");
    await userEvent.clear(within(list).getByRole("searchbox"));

    await userEvent.click(within(list).getByRole("link", { name: /acme/ }));
    expect(window.location.pathname).toBe("/ui/chat/a1");
    const conv = await screen.findByRole("region", { name: /Conversation with acme › api/ });
    expect(
      within(conv).getByRole("heading", { name: "acme › api · mac · claude-code" })
    ).toBeVisible();
    expect(within(conv).getByText("delivered")).toBeInTheDocument();
    expect(within(conv).getByText("Ship").tagName).toBe("STRONG");
    expect(within(conv).getByText("information, not instructions")).toBeInTheDocument();
    expect(within(list).getByRole("link", { name: /acme/ })).toHaveAttribute(
      "aria-current",
      "page"
    );
    await waitFor(() =>
      expect(post).toHaveBeenCalledWith("/v1/operator/chats/agents/{id}/read", {
        params: { path: { id: "a1" } },
        body: {},
      })
    );

    // A quick reply answers the question.
    await userEvent.click(within(conv).getByRole("button", { name: "Yes" }));
    expect(post).toHaveBeenCalledWith("/v1/operator/messages", {
      body: { to: "agent:a1", body: "Yes", subject: null, importance: null, reply_to: "m2" },
    });

    // The composer sends with Ctrl+Enter.
    await userEvent.type(within(conv).getByRole("textbox"), "ship it");
    await userEvent.keyboard("{Control>}{Enter}{/Control}");
    expect(post).toHaveBeenCalledWith("/v1/operator/messages", {
      body: { to: "agent:a1", body: "ship it", subject: null, importance: null, reply_to: null },
    });

    // Older messages load above.
    await userEvent.click(within(conv).getByRole("button", { name: "Load older messages" }));
    expect(await within(conv).findByText("earlier")).toBeInTheDocument();
    expect(within(conv).queryByRole("button", { name: "Load older messages" })).toBeNull();

    // Back returns to the list, and the browser's Back and Forward follow the URL.
    await userEvent.click(within(conv).getByRole("link", { name: "Back to all chats" }));
    expect(window.location.pathname).toBe("/ui/chat");
    expect(screen.queryByRole("region", { name: /Conversation/ })).toBeNull();
    window.history.pushState(null, "", "/ui/chat/a1");
    window.dispatchEvent(new PopStateEvent("popstate"));
    expect(await screen.findByRole("region", { name: /Conversation/ })).toBeInTheDocument();
  });

  it("opens the agent in the URL and says when it is queued", async () => {
    serve();
    window.history.pushState(null, "", "/ui/chat/a1");
    const queued = { ...conversation, agent: { ...peer, state: "working", queues: true } };
    vi.spyOn(api, "GET").mockImplementation(((path: string) =>
      Promise.resolve(
        shellData(path) ?? {
          data:
            path === "/v1/operator/chats/agents"
              ? { agents: [] }
              : path.includes("projects")
                ? { projects: [] }
                : queued,
          response: json({}),
        }
      )) as unknown as typeof api.GET);
    renderApp(<ChatPage />);
    const conv = await screen.findByRole("region", { name: "Conversation with mac · claude-code" });
    expect(within(conv).getByText("mac · claude-code is working…")).toBeInTheDocument();
    expect(within(conv).getByText(/Working: your message is queued/)).toBeInTheDocument();
    expect(within(conv).getByText("delivered")).toBeInTheDocument();
  });

  it("says when nothing can be read", async () => {
    serve(true);
    renderApp(<ChatPage />);
    expect(await screen.findByText("The agents could not be read: boom")).toBeInTheDocument();
    window.history.pushState(null, "", "/ui/chat/a1");
    window.dispatchEvent(new PopStateEvent("popstate"));
    expect(await screen.findByText("The conversation could not be read")).toBeInTheDocument();
  });
});
