// ```mermaid fences become <pre class="mermaid"> blocks that MarkdownContent.astro renders in
// the browser. Raw HTML has no <code> child, so Expressive Code leaves it alone.
const escape = (s) => s.replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;');

export const mermaidHtml = (source) =>
  `<pre class="mermaid" data-pagefind-ignore>${escape(source)}</pre>`;

// A Sätteri mdast plugin, registered beside repo-links.
export function mermaidPlugin() {
  return {
    name: 'mermaid',
    code: (node) => (node.lang === 'mermaid' ? { type: 'html', value: mermaidHtml(node.value) } : undefined),
  };
}
