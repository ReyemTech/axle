// A small markdown renderer for agent-written text (plans, posts, questions). It builds React
// elements, so no HTML string is ever injected: a `<script>` in the text is shown as text.
// Links open only http(s) URLs and same-site paths. It covers what agents write: headings,
// paragraphs, lists, fenced code, inline code, bold, italics and links.
// shortcut: no tables, block quotes or nested lists; upgrade to a vetted library if plans need them.
import type { ReactNode } from "react";

/** Whether a link target is safe to open: http(s), or a path on this site. */
export function safeHref(href: string): boolean {
  if (href.startsWith("/") && !href.startsWith("//")) return true;
  try {
    const url = new URL(href);
    return url.protocol === "https:" || url.protocol === "http:";
  } catch {
    return false;
  }
}

const INLINE = /(`[^`]+`)|(\*\*[^*]+\*\*)|(\*[^*\s][^*]*\*|_[^_\s][^_]*_)|(\[[^\]]+\]\([^)\s]+\))/;

/** One line's inline marks as React nodes. */
export function inline(text: string, key = "i"): ReactNode[] {
  const out: ReactNode[] = [];
  let rest = text;
  let n = 0;
  for (let m = INLINE.exec(rest); m; m = INLINE.exec(rest)) {
    if (m.index > 0) out.push(rest.slice(0, m.index));
    const [token] = m;
    const k = `${key}-${n++}`;
    if (m[1]) {
      out.push(
        <code key={k} className="rounded-sm bg-surface-2 px-xs font-mono text-meta">
          {token.slice(1, -1)}
        </code>
      );
    } else if (m[2]) {
      out.push(<strong key={k}>{inline(token.slice(2, -2), k)}</strong>);
    } else if (m[3]) {
      out.push(<em key={k}>{inline(token.slice(1, -1), k)}</em>);
    } else {
      const split = token.indexOf("](");
      const label = token.slice(1, split);
      const href = token.slice(split + 2, -1);
      out.push(
        safeHref(href) ? (
          <a
            key={k}
            href={href}
            className="text-accent-text underline"
            {...(href.startsWith("/") ? {} : { target: "_blank", rel: "noopener noreferrer" })}
          >
            {label}
          </a>
        ) : (
          label
        )
      );
    }
    rest = rest.slice(m.index + token.length);
  }
  if (rest) out.push(rest);
  return out;
}

const BULLET = /^\s*[-*+]\s+/;
const NUMBER = /^\s*\d+[.)]\s+/;

/** Markdown text as blocks of React elements. */
export function Markdown({ text }: { text: string }) {
  const lines = text.replace(/\r\n?/g, "\n").split("\n");
  const blocks: ReactNode[] = [];
  let i = 0;
  while (i < lines.length) {
    const line = lines[i] ?? "";
    const key = `b${i}`;
    if (line.trim() === "") {
      i++;
    } else if (line.startsWith("```")) {
      const code: string[] = [];
      for (i++; i < lines.length && !(lines[i] ?? "").startsWith("```"); i++)
        code.push(lines[i] ?? "");
      i++;
      blocks.push(
        <pre key={key} className="overflow-x-auto rounded-sm bg-surface-2 p-sm font-mono text-meta">
          <code>{code.join("\n")}</code>
        </pre>
      );
    } else if (/^#{1,6}\s/.test(line)) {
      const body = line.replace(/^#+\s+/, "");
      blocks.push(
        <p key={key} className="text-title">
          {inline(body, key)}
        </p>
      );
      i++;
    } else if (BULLET.test(line) || NUMBER.test(line)) {
      const ordered = NUMBER.test(line);
      const marker = ordered ? NUMBER : BULLET;
      const items: ReactNode[] = [];
      for (; i < lines.length && marker.test(lines[i] ?? ""); i++) {
        items.push(<li key={i}>{inline((lines[i] ?? "").replace(marker, ""), `${key}-${i}`)}</li>);
      }
      blocks.push(
        ordered ? (
          <ol key={key} className="list-decimal pl-lg">
            {items}
          </ol>
        ) : (
          <ul key={key} className="list-disc pl-lg">
            {items}
          </ul>
        )
      );
    } else {
      const para: string[] = [];
      for (
        ;
        i < lines.length &&
        (lines[i] ?? "").trim() !== "" &&
        !/^(```|#{1,6}\s)/.test(lines[i] ?? "") &&
        !BULLET.test(lines[i] ?? "") &&
        !NUMBER.test(lines[i] ?? "");
        i++
      )
        para.push(lines[i] ?? "");
      blocks.push(<p key={key}>{inline(para.join(" "), key)}</p>);
    }
  }
  return <div className="flex max-w-[80ch] flex-col gap-sm text-body">{blocks}</div>;
}
