import { describe, expect, it } from "vitest";
import { row } from "./backlog-fixtures";
import {
  actionsFor,
  byAge,
  byPriority,
  byRank,
  facts,
  flatten,
  previewNote,
  reasonWords,
  startConsequence,
  stillShown,
} from "./backlog-model";

describe("flatten", () => {
  it("numbers parked rows, their subtasks under them, and keeps active rows apart", () => {
    const epic = row("e", { children: [row("e1"), row("e2")] });
    const { parked, active } = flatten([
      { project_id: "p1", rows: [row("a"), epic], active: [row("s", { rankable: false })] },
    ]);
    expect(parked.map((i) => i.order)).toEqual(["1", "2", "2.1", "2.2"]);
    expect(parked[2]?.parent?.task.id).toBe("e");
    expect(active.map((i) => [i.row.task.id, i.order])).toEqual([["s", ""]]);
    const [first, , sub] = parked;
    if (!first || !sub) throw new Error("rows");
    expect(byRank(sub, first)).toBeGreaterThan(0);
    expect(byRank(first, first)).toBe(0);
  });
});

describe("sorting and words", () => {
  const items = flatten([
    {
      project_id: "p1",
      active: [],
      rows: [
        row("a", {}, { priority: "low", created_at: "2027-01-01T00:00:00Z" }),
        row("b", {}, { priority: "urgent", created_at: "2027-01-02T00:00:00Z" }),
      ],
    },
  ]).parked;
  it("sorts urgent first and newest first", () => {
    expect([...items].sort(byPriority).map((i) => i.row.task.id)).toEqual(["b", "a"]);
    expect([...items].sort(byAge).map((i) => i.row.task.id)).toEqual(["b", "a"]);
  });

  it("says every fact in words", () => {
    const r = row(
      "x",
      {
        parked_by_axle: true,
        blockers: [{ id: "0192aaaa-bbbb-7ccc-8ddd-0000deadbeef", in_backlog: true }],
        docs: ["spec.md"],
        epic: { started: 1, total: 3 },
      },
      { priority: "high", status: "open" }
    );
    expect(facts(r)).toEqual([
      "Now open",
      "High priority",
      "Parked by Axle: keeps being released",
      "Blocked by axl-deadbeef · in backlog",
      "Docs: spec.md",
      "Epic · 1 of 3 started",
    ]);
  });

  it("names what a Start moves and a preview note", () => {
    expect(startConsequence(row("a"))).toBeNull();
    expect(startConsequence(row("a", { starts: 3, gated: 1 }))).toMatch(
      /^Starts 3 tasks: .* 1 is blocked by tasks still in the backlog/
    );
    expect(previewNote({ starts: 3, gated: 2, plan_first: true })).toBe(
      "Starts 3 tasks, subtasks included · 2 are blocked by tasks still in the backlog · It requires a plan: an agent plans it first"
    );
    expect(previewNote({})).toBe("");
    expect(reasonWords("plan_approved")).toBe("Plan already approved");
    expect(reasonWords(null)).toBe("Skipped");
  });
});

describe("actionsFor", () => {
  const items = flatten([
    {
      project_id: "p1",
      active: [],
      rows: [
        row("a", { down: { after: "b", before: null } }),
        row("b", { up: { after: null, before: "a" }, ranked: true, can_plan: false, starts: 3 }),
        row("c", { starts: 0, can_plan: false }),
      ],
    },
  ]).parked;
  const [a, b, c] = items;
  if (!a || !b || !c) throw new Error("rows");

  it("offers nothing without a selection", () => {
    expect(actionsFor([])).toEqual([]);
  });

  it("offers one task only what its state allows, Start first", () => {
    expect(actionsFor([a]).map((o) => [o.label, o.primary ?? false])).toEqual([
      ["Start", true],
      ["Plan this", false],
      ["Move down", false],
      ["Open the task", false],
    ]);
    expect(actionsFor([b]).map((o) => o.label)).toEqual([
      "Start 3 tasks…",
      "Move up",
      "Clear rank",
      "Open the task",
    ]);
    // Nothing to start or plan: the first valid action is the primary one.
    expect(actionsFor([c]).map((o) => [o.label, o.primary ?? false])).toEqual([
      ["Open the task", true],
    ]);
  });

  it("offers several tasks the bulk actions with counts", () => {
    const offered = actionsFor([a, b]);
    expect(offered.map((o) => o.label)).toEqual([
      "Start 2 tasks…",
      "Request 2 plans…",
      "Clear selection",
    ]);
    expect(offered[0]?.intent).toEqual({ kind: "bulk", action: "start", ids: ["a", "b"] });
  });

  it("drops ticks of rows no longer shown", () => {
    expect(stillShown(new Set(["a", "gone"]), items).map((i) => i.row.task.id)).toEqual(["a"]);
  });
});
