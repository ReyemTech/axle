import { act, screen } from "@testing-library/react";
import { focusManager } from "@tanstack/react-query";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { json, renderApp } from "@/test/render";
import { QUEUE_REFRESH_MS, useQueue } from "./board";
import { api } from "./client";
import { NEEDS_REFRESH_MS, useNeeds } from "./shell";

function Needs() {
  const n = useNeeds();
  return <p>{n.data ? `${n.data.needs.length} need you` : "counting"}</p>;
}

function Queue() {
  const q = useQueue(null);
  return <p>{q.data ? `${q.data.groups.length} groups` : "reading"}</p>;
}

beforeEach(() => {
  vi.useFakeTimers({ shouldAdvanceTime: true });
});

afterEach(() => {
  focusManager.setFocused(undefined);
  vi.useRealTimers();
  vi.restoreAllMocks();
});

describe("useNeeds", () => {
  it("re-reads every minute while the tab is visible, and not while it is hidden", async () => {
    const get = vi
      .spyOn(api, "GET")
      .mockResolvedValue({ data: { needs: [] }, response: json({}) } as never);
    renderApp(<Needs />);
    expect(await screen.findByText("0 need you")).toBeInTheDocument();
    expect(get).toHaveBeenCalledTimes(1);
    await act(async () => vi.advanceTimersByTimeAsync(NEEDS_REFRESH_MS));
    expect(get).toHaveBeenCalledTimes(2);
    act(() => focusManager.setFocused(false));
    await act(async () => vi.advanceTimersByTimeAsync(NEEDS_REFRESH_MS * 3));
    expect(get).toHaveBeenCalledTimes(2);
    // Back in view: re-read at once (focus), then every minute again.
    act(() => focusManager.setFocused(true));
    await act(async () => vi.advanceTimersByTimeAsync(0));
    expect(get).toHaveBeenCalledTimes(3);
  });
});

describe("useQueue", () => {
  it("re-reads every minute while the tab is visible (a rank from elsewhere sends no event)", async () => {
    const get = vi
      .spyOn(api, "GET")
      .mockResolvedValue({ data: { groups: [] }, response: json({}) } as never);
    renderApp(<Queue />);
    expect(await screen.findByText("0 groups")).toBeInTheDocument();
    expect(get).toHaveBeenCalledTimes(1);
    await act(async () => vi.advanceTimersByTimeAsync(QUEUE_REFRESH_MS));
    expect(get).toHaveBeenCalledTimes(2);
    act(() => focusManager.setFocused(false));
    await act(async () => vi.advanceTimersByTimeAsync(QUEUE_REFRESH_MS * 3));
    expect(get).toHaveBeenCalledTimes(2);
  });
});
