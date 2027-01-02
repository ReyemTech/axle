import { afterEach, describe, expect, it, vi } from "vitest";
import { json } from "@/test/render";
import { ApiError, classicRequest, createApi, csrfToken, unwrap } from "./client";

const base = "http://localhost/ui/api";

function capture(response: Response = json({ paused: false })) {
  const seen: Request[] = [];
  const fetch = vi.fn((r: Request) => {
    seen.push(r);
    return Promise.resolve(response.clone());
  });
  return { seen, api: createApi({ baseUrl: base, fetch }) };
}

afterEach(() => {
  document.head.innerHTML = "";
});

describe("api client", () => {
  it("calls the operator API under /ui/api", async () => {
    const { seen, api } = capture();
    const out = unwrap(await api.GET("/v1/operator/wake-pause"));
    expect(out).toEqual({ paused: false });
    expect(seen[0]?.url).toBe(`${base}/v1/operator/wake-pause`);
    expect(seen[0]?.headers.get("X-CSRF-Token")).toBeNull();
  });

  it("sends the shell's CSRF token on a write, and not on a read", async () => {
    document.head.innerHTML = '<meta name="csrf-token" content="t0k">';
    expect(csrfToken()).toBe("t0k");
    const { seen, api } = capture();
    await api.POST("/v1/operator/wake-pause", { body: { paused: true } });
    await api.GET("/v1/operator/wake-pause");
    expect(seen[0]?.headers.get("X-CSRF-Token")).toBe("t0k");
    expect(seen[1]?.headers.get("X-CSRF-Token")).toBeNull();
  });

  it("sends no CSRF header without the meta tag (the preview)", async () => {
    expect(csrfToken()).toBeNull();
    const { seen, api } = capture();
    await api.POST("/v1/operator/wake-pause", { body: { paused: true } });
    expect(seen[0]?.headers.get("X-CSRF-Token")).toBeNull();
  });

  it("turns a failure into an ApiError with the server's words", async () => {
    const { api } = capture(json({ error: "task changed" }, 409));
    const result = await api.GET("/v1/operator/wake-pause");
    expect(() => unwrap(result)).toThrow(new ApiError(409, "task changed"));
    const bare = capture(new Response(null, { status: 401, statusText: "Unauthorized" }));
    const r = await bare.api.GET("/v1/operator/wake-pause");
    expect(() => unwrap(r)).toThrow("401 Unauthorized");
  });
});

describe("signed out", () => {
  it("reads the login page a signed-out request was sent to as a 401", async () => {
    const page = new Response("<html>", { headers: { "Content-Type": "text/html" } });
    Object.defineProperty(page, "redirected", { value: true });
    Object.defineProperty(page, "url", { value: "http://localhost/ui/login" });
    const api = createApi({ baseUrl: base, fetch: () => Promise.resolve(page) });
    const res = await api.GET("/v1/operator/me");
    expect(res.response.status).toBe(401);
    expect(() => unwrap(res)).toThrow(new ApiError(401, "Not signed in"));
  });
});

describe("classicRequest", () => {
  it("posts a form with the CSRF header and does not follow the redirect", async () => {
    document.head.innerHTML = '<meta name="csrf-token" content="t0k">';
    const send = vi.fn().mockResolvedValue({ type: "opaqueredirect", ok: false, status: 0 });
    await classicRequest("/ui/scope", { project: "p1" }, send);
    expect(send).toHaveBeenCalledWith("/ui/scope", {
      method: "POST",
      credentials: "same-origin",
      redirect: "manual",
      headers: {
        "X-CSRF-Token": "t0k",
        "Content-Type": "application/x-www-form-urlencoded",
      },
      body: "project=p1",
    });
  });

  it("sends a plain GET, and a refusal is an ApiError", async () => {
    const send = vi
      .fn()
      .mockResolvedValue({ type: "basic", ok: false, status: 403, statusText: "Forbidden" });
    await expect(classicRequest("/ui/board/density?set=compact", undefined, send)).rejects.toThrow(
      new ApiError(403, "403 Forbidden")
    );
    expect(send).toHaveBeenCalledWith("/ui/board/density?set=compact", {
      method: "GET",
      credentials: "same-origin",
      redirect: "manual",
      headers: {},
    });
  });
});
