import { describe, expect, it } from "vitest";
import { specDiff, specLineWords } from "./spec-diff";

const spec = (name: string, run = "true", then = "it holds") => ({
  name,
  given: "a task",
  when: "it runs",
  then,
  run,
});

describe("specDiff", () => {
  it("names each added, removed, re-run and reworded spec", () => {
    const lines = specDiff(
      [spec("kept"), spec("runs", "a"), spec("words"), spec("gone", "old")],
      [spec("kept"), spec("runs", "b"), spec("words", "true", "it passes"), spec("new", "n")]
    );
    expect(lines.map((l) => [l.name, l.kind])).toEqual([
      ["runs", "run"],
      ["words", "text"],
      ["new", "added"],
      ["gone", "removed"],
    ]);
    expect(lines[1]?.wording).toEqual([{ field: "then", before: "it holds", after: "it passes" }]);
    expect(lines[2]?.wording).toHaveLength(3);
    expect(lines.map(specLineWords)).toEqual([
      "Changes runs: its check command goes from a to b",
      "Changes the wording of words; its check command stays true",
      "Adds new, checked by n",
      "Removes gone, which was checked by old",
    ]);
  });
});
