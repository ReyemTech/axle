import { describe, expect, it } from "vitest";
import { cn } from "./utils";

describe("cn", () => {
  it("keeps a type style beside a colour and lets the later utility win", () => {
    expect(cn("text-meta text-ink", "text-muted")).toBe("text-meta text-muted");
    expect(cn("px-2", false, "px-3")).toBe("px-3");
  });
});
