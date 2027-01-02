import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, it } from "vitest";
import { Button } from "@/components/ui/button";
import { ScopeProvider, useScope } from "./scope";

function Pick() {
  const { project, choose } = useScope();
  return (
    <>
      <span>scope {project ?? "all"}</span>
      <Button onClick={() => void choose("p2")}>B</Button>
      <Button onClick={() => void choose(null)}>All</Button>
    </>
  );
}

/** Opens `url`, mounts the provider and picks project B. */
async function pickB(url: string) {
  window.history.replaceState(null, "", url);
  render(
    <QueryClientProvider client={new QueryClient()}>
      <ScopeProvider>
        <Pick />
      </ScopeProvider>
    </QueryClientProvider>
  );
  const u = userEvent.setup();
  await u.click(screen.getByRole("button", { name: "B" }));
  expect(await screen.findByText("scope p2")).toBeInTheDocument();
  return u;
}

afterEach(() => window.history.replaceState(null, "", "/"));

describe("ScopeProvider.choose", () => {
  it("rewrites the URL's ?project= so a reload keeps the chosen scope", async () => {
    const u = await pickB("/ui/backlog?project=p1&q=x#top");
    expect(window.location.pathname + window.location.search + window.location.hash).toBe(
      "/ui/backlog?project=p2&q=x#top"
    );
    await u.click(screen.getByRole("button", { name: "All" }));
    expect(await screen.findByText("scope all")).toBeInTheDocument();
    expect(window.location.search).toBe("?q=x");
  });

  it("leaves a URL without ?project= alone", async () => {
    await pickB("/ui/backlog?q=x");
    expect(window.location.search).toBe("?q=x");
  });
});
