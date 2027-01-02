// @vitest-environment node
// DESIGN.md's front matter is the source of the design tokens; tokens.css must match it.
import { readFileSync, readdirSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { describe, expect, it } from "vitest";
import { parse } from "yaml";

const read = (rel: string) => readFileSync(fileURLToPath(new URL(rel, import.meta.url)), "utf8");

interface Typography {
  fontFamily: string;
  fontSize: string;
  fontWeight?: number;
  lineHeight?: number;
  letterSpacing?: string;
}
interface FrontMatter {
  colors: Record<string, string>;
  typography: Record<string, Typography>;
  rounded: Record<string, string>;
  spacing: Record<string, string>;
}

const design = parse(read("../../../DESIGN.md").split(/^---$/m)[1] ?? "") as FrontMatter;
const css = read("./tokens.css");

/** Every `--name: value;` declaration in tokens.css, the last one winning. */
const vars = new Map(
  [...css.matchAll(/^\s*(--[\w*-]+):\s*([^;]+);/gm)].map((m) => [m[1] ?? "", (m[2] ?? "").trim()])
);

describe("tokens.css matches DESIGN.md", () => {
  it("has every colour, with its dark twin", () => {
    const { colors } = design;
    const expected: Record<string, string> = {};
    for (const [name, light] of Object.entries(colors)) {
      if (name.endsWith("-dark") && colors[name.slice(0, -5)] !== undefined) continue;
      const dark = colors[`${name}-dark`];
      expected[name] = dark ? `light-dark(${light}, ${dark})` : light;
    }
    const actual = Object.fromEntries(Object.keys(expected).map((n) => [n, vars.get(`--${n}`)]));
    expect(actual).toEqual(expected);
    for (const name of Object.keys(expected)) {
      expect(vars.get(`--color-${name}`), `--color-${name}`).toBe(`var(--${name})`);
    }
  });

  it("defines no colour DESIGN.md lacks", () => {
    const known = new Set(Object.keys(design.colors).map((n) => `--color-${n}`));
    const extra = [...vars.keys()].filter(
      (k) =>
        k.startsWith("--color-") && !known.has(k) && !/^--color-(\*|transparent|current)$/.test(k)
    );
    expect(extra).toEqual([]);
  });

  it("has every type style", () => {
    const families = new Set(
      [...vars.entries()].filter(([k]) => k.startsWith("--font-")).map(([, v]) => v)
    );
    for (const [name, t] of Object.entries(design.typography)) {
      const p = `--text-${name}`;
      expect(vars.get(p), p).toBe(t.fontSize);
      expect(vars.get(`${p}--line-height`), p).toBe(t.lineHeight?.toString());
      expect(vars.get(`${p}--font-weight`), p).toBe(t.fontWeight?.toString());
      expect(vars.get(`${p}--letter-spacing`), p).toBe(t.letterSpacing);
      expect(families.has(t.fontFamily), `${name} family ${t.fontFamily}`).toBe(true);
    }
  });

  it("has every radius and spacing step", () => {
    for (const [name, v] of Object.entries(design.rounded))
      expect(vars.get(`--radius-${name}`)).toBe(v);
    for (const [name, v] of Object.entries(design.spacing))
      expect(vars.get(`--spacing-${name}`)).toBe(v);
  });

  it("turns off Tailwind's shadows", () => {
    expect(vars.get("--shadow-*")).toBe("initial");
  });
});

describe("named spacing steps", () => {
  it("are never used as widths or heights", () => {
    // --spacing-xs…xl make `max-w-xs` 4px (it is 20rem in stock Tailwind): a tooltip shrank to
    // one word per line that way. Boxes are sized with numbers instead.
    const dir = fileURLToPath(new URL("..", import.meta.url));
    const files = readdirSync(dir, { recursive: true, encoding: "utf8" }).filter(
      (f) => f.endsWith(".tsx") && !f.endsWith(".test.tsx")
    );
    const bad = files.flatMap((f) =>
      [
        ...readFileSync(`${dir}/${f}`, "utf8").matchAll(
          /\b(?:max-|min-)?[wh]-(?:xs|sm|md|lg|xl)\b/g
        ),
      ].map((m) => `${f}: ${m[0]}`)
    );
    expect(bad).toEqual([]);
  });
});
