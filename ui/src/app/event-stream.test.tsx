import { act, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { api } from "@/api/client";
import { queryKeys } from "@/api/queryKeys";
import { json, renderApp } from "@/test/render";
import { EventStreamProvider, useStreamState } from "./event-stream";

/** A stand-in for the browser's EventSource the test drives by hand. */
class FakeSource {
  static CONNECTING = 0;
  static OPEN = 1;
  static CLOSED = 2;
  static all: FakeSource[] = [];
  readyState = FakeSource.CONNECTING;
  onopen: (() => void) | null = null;
  onmessage: ((e: { data: string }) => void) | null = null;
  onerror: (() => void) | null = null;
  listeners = new Map<string, () => void>();
  constructor(readonly url: string) {
    FakeSource.all.push(this);
  }
  addEventListener(name: string, fn: () => void) {
    this.listeners.set(name, fn);
  }
  close() {
    this.readyState = FakeSource.CLOSED;
  }
  open() {
    this.readyState = FakeSource.OPEN;
    this.onopen?.();
  }
  fail(closed = true) {
    this.readyState = closed ? FakeSource.CLOSED : FakeSource.CONNECTING;
    this.onerror?.();
  }
}

function State() {
  return <p>stream {useStreamState()}</p>;
}

beforeEach(() => {
  FakeSource.all = [];
  vi.stubGlobal("EventSource", FakeSource);
  vi.useFakeTimers();
});

afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

function mount(onSignedOut?: () => void) {
  return renderApp(
    <EventStreamProvider {...(onSignedOut ? { onSignedOut } : {})}>
      <State />
    </EventStreamProvider>
  );
}

const flush = () => act(async () => vi.advanceTimersByTimeAsync(300));

describe("EventStreamProvider", () => {
  it("invalidates the event's queries, batched, and everything on a reset", async () => {
    const { client } = mount();
    const spy = vi.spyOn(client, "invalidateQueries");
    const s = FakeSource.all[0];
    expect(s?.url).toBe("/ui/api/v1/operator/events");
    act(() => s?.open());
    expect(screen.getByText("stream live")).toBeInTheDocument();
    act(() => {
      s?.onmessage?.({ data: JSON.stringify({ type: "task.changed", data: { task: "t" } }) });
      s?.onmessage?.({ data: JSON.stringify({ type: "task.changed", data: { task: "t" } }) });
      s?.onmessage?.({ data: "not json" });
    });
    await flush();
    expect(spy).toHaveBeenCalledTimes(5);
    expect(spy).toHaveBeenCalledWith({ queryKey: queryKeys.task("t") });
    spy.mockClear();
    act(() => s?.listeners.get("reset")?.());
    await flush();
    expect(spy).toHaveBeenCalledExactlyOnceWith({ queryKey: queryKeys.all });
  });

  it("re-reads everything after the browser reconnects", async () => {
    const { client } = mount();
    const spy = vi.spyOn(client, "invalidateQueries");
    const s = FakeSource.all[0];
    act(() => s?.open());
    act(() => s?.fail(false));
    expect(screen.getByText("stream reconnecting")).toBeInTheDocument();
    act(() => s?.open());
    await flush();
    expect(spy).toHaveBeenCalledExactlyOnceWith({ queryKey: queryKeys.all });
  });

  it("reconnects with backoff while the session holds", async () => {
    vi.spyOn(api, "GET").mockResolvedValue({ data: {}, response: json({}) } as never);
    mount();
    act(() => FakeSource.all[0]?.fail());
    await act(async () => vi.advanceTimersByTimeAsync(999));
    expect(FakeSource.all).toHaveLength(1);
    await act(async () => vi.advanceTimersByTimeAsync(1));
    expect(FakeSource.all).toHaveLength(2);
    act(() => FakeSource.all[1]?.fail());
    await act(async () => vi.advanceTimersByTimeAsync(2000));
    expect(FakeSource.all).toHaveLength(3);
  });

  it("stops and signs out when the session is gone", async () => {
    vi.spyOn(api, "GET").mockResolvedValue({
      error: { error: "Not signed in" },
      response: json({}, 401),
    } as never);
    const signedOut = vi.fn();
    const { unmount } = mount(signedOut);
    act(() => FakeSource.all[0]?.fail());
    await act(async () => vi.advanceTimersByTimeAsync(60_000));
    expect(signedOut).toHaveBeenCalledOnce();
    expect(FakeSource.all).toHaveLength(1);
    expect(screen.getByText("stream off")).toBeInTheDocument();
    unmount();
  });

  it("is off without EventSource", () => {
    vi.stubGlobal("EventSource", undefined);
    mount();
    expect(screen.getByText("stream off")).toBeInTheDocument();
  });
});
