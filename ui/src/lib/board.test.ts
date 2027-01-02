import { describe, expect, it } from "vitest";
import type { Queue } from "@/api/board";
import {
  aspectOf,
  cardCount,
  columnKey,
  countWords,
  emptyWords,
  movesFor,
  neighbours,
  phoneLayout,
  reordered,
} from "./board";
import { card, column, task } from "@/test/board-data";

describe("movesFor", () => {
  it("offers only the moves the card's state allows", () => {
    const to = (status: string, requested = false) =>
      movesFor(card("a", status), requested).map((m) => m.to);
    expect(to("open")).toEqual(["backlog", "done"]);
    expect(to("open", true)).toEqual([]);
    expect(to("planning")).toEqual(["open"]);
    const planOnly = card("a", "planning");
    planOnly.task.plan_only = true;
    expect(movesFor(planOnly).map((m) => m.to)).toEqual(["open", "backlog"]);
    expect(to("claimed")).toEqual(["open", "done"]);
    expect(to("blocked")).toEqual(["open", "done"]);
    expect(to("review")).toEqual(["open", "done"]);
    expect(to("delivering")).toEqual(["advance", "open", "done"]);
    expect(to("done")).toEqual([]);
    expect(movesFor(card("a", "delivering"))[2]?.detail).toMatch(/skipping/);
  });
});

describe("columns", () => {
  it("names aspects, counts, keys and empty columns in words", () => {
    expect(["open", "claimed", "review", "done", "x"].map(aspectOf)).toEqual([
      "neutral",
      "red",
      "amber",
      "green",
      "neutral",
    ]);
    const open = column("open", [card("a")], { requested: [card("b")] });
    expect(cardCount(open)).toBe(2);
    expect(countWords(open)).toBe("2 cards");
    expect(countWords(column("blocked", [card("a", "blocked")]))).toBe("1 card");
    expect(countWords(column("done", [], { done: { unseen: 3, auto_unseen: 0 } }))).toBe(
      "3 unseen"
    );
    expect(columnKey(column("delivering", [], { stage: "in_pr" }))).toBe("delivering-in_pr");
    expect(columnKey(open)).toBe("open");
    expect(emptyWords(column("blocked", []))).toBe("Nothing blocked.");
    expect(emptyWords(column("delivering", [], { stage: "in_pr" }))).toBe(
      "Nothing waiting for in pr."
    );
  });

  it("reads the phone layout flag, the grouped list by default", () => {
    expect(phoneLayout("")).toBe("list");
    expect(phoneLayout("?phone=list")).toBe("list");
    expect(phoneLayout("?phone=columns")).toBe("columns");
  });
});

describe("the Queue", () => {
  const item = (id: string, ranked = false) => ({
    task: task(id),
    ranked,
    reason: "oldest first",
    unblocks: 0,
  });
  const q: Queue = {
    groups: [{ priority: "high", items: [item("a"), item("b"), item("c", true)] }],
  };
  const order = (x: Queue) => x.groups[0]?.items.map((i) => i.task.id);

  it("applies a rank as the server will", () => {
    expect(order(reordered(q, { task: "c", position: "top" }))).toEqual(["c", "a", "b"]);
    expect(order(reordered(q, { task: "b", position: "up" }))).toEqual(["b", "a", "c"]);
    expect(order(reordered(q, { task: "a", position: "down" }))).toEqual(["b", "a", "c"]);
    expect(order(reordered(q, { task: "a", position: "bottom" }))).toEqual(["b", "c", "a"]);
    expect(order(reordered(q, { task: "a", after: "c", before: null }))).toEqual(["b", "c", "a"]);
    expect(order(reordered(q, { task: "c", after: null, before: "a" }))).toEqual(["c", "a", "b"]);
    const cleared = reordered(q, { task: "c", clear: true });
    expect(order(cleared)).toEqual(["a", "b", "c"]);
    expect(cleared.groups[0]?.items[2]?.ranked).toBe(false);
    expect(reordered(q, { task: "zzz", position: "top" })).toEqual(q);
  });

  it("names a drop's new neighbours", () => {
    expect(neighbours(["a", "b", "c"], "a", 2)).toEqual({ after: "c", before: null });
    expect(neighbours(["a", "b", "c"], "c", 0)).toEqual({ after: null, before: "a" });
    expect(neighbours(["a", "b", "c"], "a", 1)).toEqual({ after: "b", before: "c" });
  });
});
