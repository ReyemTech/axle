// The one place the UI talks to the server: the operator API, typed from ui/openapi.json.
// Embedded, /ui/api is the operator table behind the session cookie; in the preview, Vite's
// proxy forwards it with a bearer (preview-proxy.ts). No token is ever held here.
import createClient, { type Middleware } from "openapi-fetch";
import type { paths } from "./schema";

/** The session's CSRF token from the server-rendered shell, when there is one. */
export function csrfToken(doc: Document = document): string | null {
  return doc.querySelector<HTMLMetaElement>('meta[name="csrf-token"]')?.content ?? null;
}

/** The server's sign-in page: `/ui/api` without a session redirects there. */
export const LOGIN = "/ui/login";

/** Whether a response is the server sending a signed-out request to its login page. */
export function toLogin(response: Response): boolean {
  return response.redirected && new URL(response.url, window.location.href).pathname === LOGIN;
}

const csrf: Middleware = {
  onRequest({ request }) {
    const token = csrfToken();
    if (token && request.method !== "GET" && request.method !== "HEAD") {
      request.headers.set("X-CSRF-Token", token);
    }
    return request;
  },
  // Signed out, `/ui/api` answers with the login page (a redirect the fetch followed): a 401,
  // as the preview's proxy answers without a token, so every caller sees one status.
  onResponse({ response }) {
    if (!toLogin(response)) return response;
    return new Response(JSON.stringify({ error: "Not signed in" }), {
      status: 401,
      headers: { "Content-Type": "application/json" },
    });
  },
};

export interface ApiOptions {
  baseUrl?: string;
  fetch?: (request: Request) => Promise<Response>;
}

export function createApi({ baseUrl = "/ui/api", fetch }: ApiOptions = {}) {
  const client = createClient<paths>({
    baseUrl,
    credentials: "same-origin",
    ...(fetch ? { fetch } : {}),
  });
  client.use(csrf);
  return client;
}

export const api = createApi();

/** A failed call: the HTTP status and the server's `error` text when it sent one. */
export class ApiError extends Error {
  constructor(
    readonly status: number,
    message: string
  ) {
    super(message);
    this.name = "ApiError";
  }
}

/** The data of a call, or an ApiError. */
export function unwrap<T>(result: { data?: T; error?: unknown; response: Response }): T {
  const { data, error, response } = result;
  if (response.ok && data !== undefined) return data;
  const text =
    typeof error === "object" &&
    error !== null &&
    "error" in error &&
    typeof error.error === "string"
      ? error.error
      : `${response.status} ${response.statusText}`.trim();
  throw new ApiError(response.status, text);
}

/**
 * A classic `/ui` route that only sets a cookie and redirects (the project scope, the card
 * density): sent with the CSRF header, without following the redirect (its page is not
 * needed; the browser stores the cookie either way).
 */
export async function classicRequest(
  path: string,
  form?: Record<string, string>,
  send: (input: string, init: RequestInit) => Promise<Response> = fetch
): Promise<void> {
  const token = csrfToken();
  const res = await send(path, {
    method: form ? "POST" : "GET",
    credentials: "same-origin",
    redirect: "manual",
    headers: {
      ...(token && form ? { "X-CSRF-Token": token } : {}),
      ...(form ? { "Content-Type": "application/x-www-form-urlencoded" } : {}),
    },
    ...(form ? { body: new URLSearchParams(form).toString() } : {}),
  });
  if (res.type !== "opaqueredirect" && !res.ok) {
    throw new ApiError(res.status, `${res.status} ${res.statusText}`.trim());
  }
}
