import { act, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { json, renderApp } from "@/test/render";
import { api } from "./client";
import { RECENT_REFRESH_MS, useRecent } from "./home";

afterEach(() => {
  vi.useRealTimers();
  vi.restoreAllMocks();
});

function RecentProbe() {
  const r = useRecent(null);
  return <p>{r.data ? `${r.data.tasks.length} recent` : "loading"}</p>;
}

describe("useRecent", () => {
  it("is re-read on a timer, as a task leaves the window without an event", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    const get = vi.spyOn(api, "GET").mockResolvedValue({
      data: { since: "2027-01-02T10:00:00Z", tasks: [] },
      response: json({}),
    } as never);
    renderApp(<RecentProbe />);
    expect(await screen.findByText("0 recent")).toBeInTheDocument();
    expect(get).toHaveBeenCalledTimes(1);
    await act(async () => vi.advanceTimersByTimeAsync(RECENT_REFRESH_MS + 10));
    expect(get).toHaveBeenCalledTimes(2);
  });
});
