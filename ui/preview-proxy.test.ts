// @vitest-environment node
import type { IncomingMessage, ServerResponse } from "node:http";
import { readFileSync } from "node:fs";
import { describe, expect, it, vi } from "vitest";
import {
  DEFAULT_HOSTS,
  DEFAULT_TARGET,
  PAGE_CSP,
  allowedHosts,
  guard,
  operatorPath,
  previewProxy,
} from "./preview-proxy.ts";

function request(
  method: string,
  headers: Record<string, string> = {},
  url = "/ui/api/v1/operator/needs"
) {
  return {
    method,
    url,
    headers: { ...headers },
  } as unknown as IncomingMessage;
}
function response() {
  const res = { writeHead: vi.fn(), end: vi.fn() };
  return res as unknown as ServerResponse & typeof res;
}
const browser = {
  origin: "https://macmini",
  cookie: "axl_session=1",
  authorization: "Bearer stolen",
};

describe("preview proxy", () => {
  it("forwards /ui/api to production without the prefix", () => {
    const p = previewProxy({})["/ui/api"];
    expect(p?.target).toBe(DEFAULT_TARGET);
    expect(p?.changeOrigin).toBe(true);
    expect(p?.rewrite?.("/ui/api/v1/operator/events")).toBe("/v1/operator/events");
    expect(previewProxy({ AXL_PREVIEW_TARGET: "http://127.0.0.1:7420" })["/ui/api"]?.target).toBe(
      "http://127.0.0.1:7420"
    );
  });

  it("adds the bearer and drops the browser's Origin and Cookie on a read", () => {
    for (const method of ["GET", "HEAD"]) {
      const req = request(method, browser);
      const res = response();
      expect(guard({ AXL_PREVIEW_TOKEN: "tok" }, req, res)).toBe(true);
      expect(req.headers).toEqual({ authorization: "Bearer tok" });
      expect(res.writeHead).not.toHaveBeenCalled();
    }
  });

  it("sends no bearer without a token, so the server answers 401", () => {
    const req = request("GET", browser);
    expect(guard({}, req, response())).toBe(true);
    expect(req.headers).toEqual({});
  });

  it("answers 405 to a write unless AXL_PREVIEW_WRITES=1", () => {
    for (const method of ["POST", "PUT", "PATCH", "DELETE"]) {
      const res = response();
      expect(guard({ AXL_PREVIEW_TOKEN: "tok" }, request(method), res)).toBe(false);
      expect(res.writeHead).toHaveBeenCalledWith(
        405,
        expect.objectContaining({ Allow: "GET, HEAD" })
      );
      expect(res.end).toHaveBeenCalled();
    }
    const req = request("POST", browser);
    expect(guard({ AXL_PREVIEW_WRITES: "1", AXL_PREVIEW_TOKEN: "tok" }, req, response())).toBe(
      true
    );
    expect(req.headers).toEqual({ authorization: "Bearer tok" });
  });

  it("stops Vite when the bypass answered, and continues otherwise", () => {
    const bypass = previewProxy({})["/ui/api"]?.bypass;
    const post = request("POST");
    expect(bypass?.(post, response(), {})).toBe(post.url);
    expect(bypass?.(request("GET"), response(), {})).toBeUndefined();
    expect(bypass?.(request("POST"), undefined, {})).toBeUndefined();
  });

  it("allows the tailnet host by default, or the listed ones", () => {
    expect(allowedHosts({})).toEqual([DEFAULT_HOSTS]);
    expect(allowedHosts({ AXL_PREVIEW_HOSTS: "a.ts.net, b.ts.net," })).toEqual([
      "a.ts.net",
      "b.ts.net",
    ]);
  });

  it("serves exactly the server's page CSP", () => {
    const rust = readFileSync(new URL("../src/ui/mod.rs", import.meta.url), "utf8");
    const literal = /const PAGE_CSP: &str = "((?:[^"\\]|\\\n\s*)*)";/.exec(rust)?.[1];
    expect(literal?.replace(/\\\n\s*/g, "")).toBe(PAGE_CSP);
  });

  it("sends the bearer to the operator API only", () => {
    for (const url of [
      "/ui/api/v1/token/revoke",
      "/ui/api/v1/operator/../token/revoke",
      "/ui/api/v1/operator/%2e%2e/token/revoke",
      "/ui/api/v1/operator/%E0%A4%A",
      "/ui/api/healthz",
    ]) {
      const req = request("GET", { cookie: "x" }, url);
      const res = response();
      expect(guard({ AXL_PREVIEW_TOKEN: "tok", AXL_PREVIEW_WRITES: "1" }, req, res), url).toBe(
        false
      );
      expect(res.writeHead).toHaveBeenCalledWith(404, expect.anything());
      expect(req.headers.authorization).toBeUndefined();
    }
    expect(operatorPath("/ui/api/v1/operator/usage?days=7")).toBe(true);
  });
});
