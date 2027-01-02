import "@testing-library/jest-dom/vitest";
import { cleanup } from "@testing-library/react";
import { afterEach } from "vitest";

afterEach(cleanup);

// jsdom lays nothing out (and a node-environment test has no DOM at all), so it has no scrollIntoView; the pages call it to follow a log.
if (typeof Element !== "undefined") {
  Element.prototype.scrollIntoView = function scrollIntoView() {
    // Nothing to scroll.
  };
}

// Node 25 and later define their own `localStorage` global (undefined without
// `--localstorage-file`), which hides jsdom's: give the tests a working one there.
if (typeof window !== "undefined" && typeof window.localStorage === "undefined") {
  const items = new Map<string, string>();
  const storage = {
    getItem: (k: string) => items.get(k) ?? null,
    setItem: (k: string, v: string) => void items.set(k, v),
    removeItem: (k: string) => void items.delete(k),
    clear: () => items.clear(),
    key: (i: number) => [...items.keys()][i] ?? null,
    get length() {
      return items.size;
    },
  };
  Object.defineProperty(window, "localStorage", { configurable: true, value: storage });
}
