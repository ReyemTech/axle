// Syntax colours for fenced code blocks in rendered markdown (src/ui/markdown.rs marks each
// `language-<name>`), with the vendored highlight.js common-languages build
// (static/highlight.min.js). highlightElement reads the block's text and writes escaped
// markup, so peer text stays inert. Blocks with no or an unknown language stay plain, as do
// all blocks without this script. Colours are app.css tokens ("syntax colours").
(() => {
  "use strict";
  if (typeof hljs !== "object") return;

  function scan(root) {
    if (!root.querySelectorAll) return;
    for (const el of root.querySelectorAll('.md pre > code[class*="language-"]:not([data-highlighted])')) {
      const lang = /(?:^|\s)language-(\S+)/.exec(el.className);
      if (lang && hljs.getLanguage(lang[1])) hljs.highlightElement(el);
    }
  }

  // htmx:load fires for the page at start and for every swapped-in fragment.
  document.addEventListener("htmx:load", (e) => scan(e.detail.elt));
})();
