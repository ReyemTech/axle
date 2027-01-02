import { afterEach, describe, expect, it, vi } from "vitest";
import { loadDraft, saveDraft } from "./drafts";

describe("drafts", () => {
  afterEach(() => {
    window.localStorage.clear();
    vi.restoreAllMocks();
  });

  it("keeps a draft per key and drops a blank one", () => {
    saveDraft("chat:a", "hello");
    saveDraft("chat:b", "other");
    expect(loadDraft("chat:a")).toBe("hello");
    expect(loadDraft("chat:b")).toBe("other");
    saveDraft("chat:a", "   ");
    expect(loadDraft("chat:a")).toBe("");
    expect(window.localStorage.getItem("axl.draft.chat:a")).toBeNull();
  });

  it("works without storage", () => {
    vi.spyOn(window.localStorage, "getItem").mockImplementation(() => {
      throw new Error("denied");
    });
    vi.spyOn(window.localStorage, "setItem").mockImplementation(() => {
      throw new Error("denied");
    });
    expect(loadDraft("x")).toBe("");
    expect(() => saveDraft("x", "text")).not.toThrow();
  });
});
