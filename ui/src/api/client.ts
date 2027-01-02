// The one place the UI talks to the server: the operator API, typed from ui/openapi.json.
// Embedded, /ui/api is the operator table behind the session cookie; in the preview, Vite's
// proxy forwards it with a bearer (preview-proxy.ts). No token is ever held here.
import createClient, { type Middleware } from "openapi-fetch";
import type { paths } from "./schema";

/** The session's CSRF token from the server-rendered shell, when there is one. */
export function csrfToken(doc: Document = document): string | null {
  return doc.querySelector<HTMLMetaElement>('meta[name="csrf-token"]')?.content ?? null;
}

const csrf: Middleware = {
  onRequest({ request }) {
    const token = csrfToken();
    if (token && request.method !== "GET" && request.method !== "HEAD") {
      request.headers.set("X-CSRF-Token", token);
    }
    return request;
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
