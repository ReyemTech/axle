import { act, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { json, renderApp } from "@/test/render";
import { ApiError, api } from "./client";
import { shouldRetry } from "./query";
import { queryKeys } from "./queryKeys";
import { useUsage } from "./usage";
import { useMutationToast, type MutationToast } from "./useMutationToast";

afterEach(() => {
  vi.restoreAllMocks();
});

function UsageProbe({ days }: { days?: number }) {
  const u = useUsage(days);
  if (u.error) return <p>failed: {u.error.message}</p>;
  return <p>{u.data ? `from ${u.data.from}` : "loading"}</p>;
}

describe("useUsage", () => {
  it("reads the usage with the days asked for", async () => {
    const get = vi.spyOn(api, "GET").mockResolvedValue({
      data: { from: "2026-12-25", by_project: [] },
      response: json({}),
    } as never);
    renderApp(<UsageProbe days={7} />);
    expect(await screen.findByText("from 2026-12-25")).toBeInTheDocument();
    expect(get).toHaveBeenCalledWith(
      "/v1/operator/usage",
      expect.objectContaining({ params: { query: { days: 7 } } })
    );
  });

  it("leaves days to the server and shows a 401 without retrying", async () => {
    const get = vi
      .spyOn(api, "GET")
      .mockResolvedValue({ error: { error: "no token" }, response: json({}, 401) } as never);
    renderApp(<UsageProbe />);
    expect(await screen.findByText("failed: no token")).toBeInTheDocument();
    expect(get).toHaveBeenCalledTimes(1);
    expect(get.mock.calls[0]?.[1]).toEqual(expect.objectContaining({ params: { query: {} } }));
  });
});

describe("shouldRetry", () => {
  it("retries network failures twice and never a 4xx", () => {
    expect(shouldRetry(0, new ApiError(404, "gone"))).toBe(false);
    expect(shouldRetry(0, new ApiError(502, "bad gateway"))).toBe(true);
    expect(shouldRetry(2, new TypeError("network"))).toBe(false);
  });
});

function Mutator(props: MutationToast<string, string>) {
  const m = useMutationToast(props);
  return (
    <p>
      <span>{m.status}</span>
      <span
        role="button"
        tabIndex={0}
        onClick={() => {
          m.mutate("x");
        }}
        onKeyDown={() => undefined}
      >
        go
      </span>
    </p>
  );
}

describe("useMutationToast", () => {
  async function run(fn: () => Promise<string>) {
    const { client } = renderApp(
      <Mutator
        run={fn}
        success="Task started"
        failure="Could not start"
        invalidates={[queryKeys.all]}
      />
    );
    const invalidate = vi.spyOn(client, "invalidateQueries");
    act(() => {
      screen.getByRole("button", { name: "go" }).click();
    });
    await waitFor(() => {
      expect(invalidate).toHaveBeenCalledWith({ queryKey: queryKeys.all });
    });
  }

  it("toasts success and re-reads the named queries", async () => {
    await run(() => Promise.resolve("ok"));
    expect(await screen.findByText("Task started")).toBeInTheDocument();
  });

  it("tells a 409 apart from a failure", async () => {
    await run(() => Promise.reject(new ApiError(409, "stale")));
    expect(await screen.findByText("Could not start: it changed meanwhile")).toBeInTheDocument();
  });

  it("shows the server's words on a failure", async () => {
    await run(() => Promise.reject(new ApiError(500, "database down")));
    expect(await screen.findByText("database down")).toBeInTheDocument();
  });
});
