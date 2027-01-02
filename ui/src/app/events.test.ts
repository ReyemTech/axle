import { afterEach, describe, expect, it, vi } from "vitest";
import { queryKeys } from "@/api/queryKeys";
import { batcher, invalidationsFor } from "./events";

afterEach(() => {
  vi.useRealTimers();
});

describe("invalidationsFor", () => {
  it("follows the design doc's event-to-query table", () => {
    expect(invalidationsFor({ type: "task.changed", data: { task: "t1" } })).toEqual([
      queryKeys.task("t1"),
      queryKeys.tasks(),
      queryKeys.board(),
      queryKeys.needs(),
      queryKeys.stats(),
      queryKeys.agents(),
      queryKeys.recent(),
    ]);
    expect(invalidationsFor({ type: "message.created", data: { message: "m" } })).toEqual([
      queryKeys.inbox(),
      queryKeys.chats(),
      queryKeys.thread(),
      queryKeys.taskDetails(),
      queryKeys.stats(),
      queryKeys.needs(),
    ]);
    for (const type of ["request.created", "request.decided"])
      expect(invalidationsFor({ type, data: { task: "t2" } })).toEqual([
        queryKeys.needs(),
        queryKeys.task("t2"),
      ]);
    expect(invalidationsFor({ type: "settings.changed", data: { key: "x" } })).toEqual([
      queryKeys.settings(),
      queryKeys.autonomy(),
    ]);
    expect(invalidationsFor({ type: "delivery.health_changed" })).toEqual([
      queryKeys.needs(),
      queryKeys.engineHealth(),
    ]);
    expect(invalidationsFor({ type: "reset" })).toEqual([queryKeys.all]);
  });

  it("ignores an unknown type and a task event without a task", () => {
    expect(invalidationsFor({ type: "agent.joined" })).toEqual([]);
    expect(invalidationsFor({ type: "task.changed", data: null })).not.toContainEqual(
      queryKeys.task("")
    );
  });
});

describe("batcher", () => {
  it("hands a burst on once, each key once, after 250ms", () => {
    vi.useFakeTimers();
    const flush = vi.fn();
    const b = batcher(flush);
    b.add([queryKeys.stats(), queryKeys.needs()]);
    b.add([queryKeys.stats()]);
    vi.advanceTimersByTime(249);
    expect(flush).not.toHaveBeenCalled();
    vi.advanceTimersByTime(1);
    expect(flush).toHaveBeenCalledExactlyOnceWith([queryKeys.stats(), queryKeys.needs()]);
  });

  it("drops keys the root covers, and cancel forgets the batch", () => {
    vi.useFakeTimers();
    const flush = vi.fn();
    const b = batcher(flush);
    b.add([queryKeys.stats(), queryKeys.all]);
    vi.advanceTimersByTime(250);
    expect(flush).toHaveBeenCalledWith([queryKeys.all]);
    b.add([queryKeys.needs()]);
    b.cancel();
    vi.advanceTimersByTime(500);
    expect(flush).toHaveBeenCalledTimes(1);
  });
});
