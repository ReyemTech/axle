import { describe, expect, it } from "vitest";
import { ORG_SEPARATOR, labelName, matchesQuery, projectLabel } from "./project";

describe("projectLabel", () => {
  it("shows a forge key as org › repo, with the server's separator", () => {
    expect(projectLabel("github.com/reyemtech/axle")).toEqual({
      org: "reyemtech",
      repo: "axle",
      text: "reyemtech › axle",
      name: null,
      search: "reyemtech › axle reyemtech/axle  github.com/reyemtech/axle",
    });
  });

  it("keeps a nested path and another host", () => {
    expect(projectLabel("gitlab.com/acme/mono/web").text).toBe("acme › mono/web");
  });

  it("uses the host as the org of a local key", () => {
    const l = projectLabel("local/mbp/notes", "notes");
    expect([l.org, l.repo, l.text, l.name]).toEqual(["mbp", "notes", "mbp › notes", null]);
  });

  it("shows a display name only when it says more than the repo", () => {
    expect(projectLabel("github.com/reyemtech/axle", "reyemtech/axle").name).toBeNull();
    expect(projectLabel("github.com/reyemtech/axle", "Axle").name).toBeNull();
    const l = projectLabel("github.com/hivepipe/branding", "HivePipe brand kit");
    expect(l.text).toBe("hivepipe › branding");
    expect(l.name).toBe("HivePipe brand kit");
    expect(l.search).toContain("HivePipe brand kit");
  });

  it("falls back to the display name, then the key, without an org", () => {
    expect(projectLabel("scratch", "Scratch pad")).toMatchObject({
      org: null,
      text: "Scratch pad",
    });
    expect(projectLabel("github.com/acme/", null)).toMatchObject({
      org: null,
      text: "github.com/acme/",
    });
  });
});

describe("labelName", () => {
  it("drops a leading org/ in any case", () => {
    expect(labelName("acme", "ACME/axle")).toBe("axle");
    expect(labelName("acme", "acmex/axle")).toBe("acmex/axle");
  });
});

describe("matchesQuery", () => {
  const search = projectLabel("github.com/hivepipe/branding", "Brand kit").search;
  it("needs every word, in any order and case", () => {
    expect(matchesQuery(search, "hivepipe")).toBe(true);
    expect(matchesQuery(search, "BRANDING hive")).toBe(true);
    expect(matchesQuery(search, "kit")).toBe(true);
    expect(matchesQuery(search, "github.com/hivepipe")).toBe(true);
    expect(matchesQuery(search, "hivepipe/branding")).toBe(true);
    expect(matchesQuery(search, "hivepipe › bra")).toBe(true);
    expect(matchesQuery(search, "reyemtech")).toBe(false);
    expect(matchesQuery(search, "")).toBe(true);
  });
});

describe("ORG_SEPARATOR", () => {
  it("is the server's, byte for byte", async () => {
    const { readFileSync } = await import("node:fs");
    const rust = readFileSync(`${process.cwd()}/../src/domain.rs`, "utf8");
    expect(/pub const ORG_SEPARATOR: &str = "([^"]*)";/.exec(rust)?.[1]).toBe(ORG_SEPARATOR);
  });
});
