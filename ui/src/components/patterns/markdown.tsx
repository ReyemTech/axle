import { cn } from "@/lib/utils";

/**
 * Markdown the server rendered (the operator API's `html`, from `service::markdown`, the
 * classic pages' renderer): raw HTML is escaped, links keep only `http`, `https` and
 * `mailto`, images become links. That renderer is the sanitiser; this is the one place
 * the app sets HTML (ESLint allows `dangerouslySetInnerHTML` nowhere else). Pass only an
 * API `html` field, never text built in the browser.
 */
export function Markdown({ html, className }: { html: string; className?: string }) {
  return <div className={cn("md", className)} dangerouslySetInnerHTML={{ __html: html }} />;
}
