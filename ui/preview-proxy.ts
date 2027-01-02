// The /ui/api proxy shared by `vite` and `vite preview`: it forwards the operator API to a
// running axl server (production by default) as the owner's device token, so the UI can be
// previewed on real data. The token stays in this Node process; nothing here reaches the
// bundle (Vite only exposes VITE_-prefixed variables to client code).
import type { IncomingMessage, ServerResponse } from "node:http";
import type { ProxyOptions } from "vite";

/** `PAGE_CSP` in src/ui/mod.rs, byte for byte; the preview serves the bundle under it. */
export const PAGE_CSP =
  "default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' data:; " +
  "connect-src 'self'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'";

export const DEFAULT_TARGET = "https://axle.cac-1.reyem.tech";
export const DEFAULT_HOSTS = "macmini.softshell-bull.ts.net";

export interface PreviewEnv {
  AXL_PREVIEW_TARGET?: string;
  AXL_PREVIEW_TOKEN?: string;
  AXL_PREVIEW_WRITES?: string;
  AXL_PREVIEW_HOSTS?: string;
}

/** Host names the preview answers besides localhost (comma-separated `AXL_PREVIEW_HOSTS`). */
export function allowedHosts(env: PreviewEnv): string[] {
  return (env.AXL_PREVIEW_HOSTS ?? DEFAULT_HOSTS)
    .split(",")
    .map((h) => h.trim())
    .filter((h) => h !== "");
}

/** Whether `url` is under /ui/api/v1/operator/, with no dot segment (raw or encoded). */
export function operatorPath(url: string): boolean {
  const path = url.split("?")[0] ?? "";
  let decoded: string;
  try {
    decoded = decodeURIComponent(path);
  } catch {
    return false;
  }
  return decoded.startsWith("/ui/api/v1/operator/") && !decoded.split(/[/\\]/).includes("..");
}

/**
 * Prepares one proxied request: refuses anything outside the operator API, refuses writes unless `AXL_PREVIEW_WRITES=1`, drops the
 * browser's `Origin` and `Cookie`, and adds the bearer. Returns false when it answered.
 */
export function guard(env: PreviewEnv, req: IncomingMessage, res: ServerResponse): boolean {
  // The bearer only ever goes to the operator API the client uses, never another /v1 route.
  if (!operatorPath(req.url ?? "")) {
    res.writeHead(404, { "Content-Type": "application/json" });
    res.end(JSON.stringify({ error: "the preview proxies /ui/api/v1/operator/ only" }));
    return false;
  }
  const method = req.method ?? "GET";
  if (method !== "GET" && method !== "HEAD" && env.AXL_PREVIEW_WRITES !== "1") {
    res.writeHead(405, { Allow: "GET, HEAD", "Content-Type": "application/json" });
    res.end(JSON.stringify({ error: "the preview is read-only; set AXL_PREVIEW_WRITES=1" }));
    return false;
  }
  delete req.headers.origin;
  delete req.headers.cookie;
  delete req.headers.authorization;
  if (env.AXL_PREVIEW_TOKEN) req.headers.authorization = `Bearer ${env.AXL_PREVIEW_TOKEN}`;
  return true;
}

export function previewProxy(env: PreviewEnv): Record<string, ProxyOptions> {
  return {
    "/ui/api": {
      target: env.AXL_PREVIEW_TARGET ?? DEFAULT_TARGET,
      changeOrigin: true,
      rewrite: (path) => path.replace(/^\/ui\/api/, ""),
      // A bypass that answered itself returns the url unchanged; Vite then stops.
      bypass: (req, res) => {
        if (res && !guard(env, req, res)) return req.url;
        return undefined;
      },
    },
  };
}
