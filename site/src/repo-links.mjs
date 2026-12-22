// Rewrites repository-relative links in the synced docs (no extra dependency):
//   foo.md#x   -> /foo/#x (relative to the page's docs/ directory; README.md -> /docs/)
//   images/... -> /images/...
//   any other repository path -> https://github.com/ReyemTech/axle/blob/main/<path>#x
import { existsSync, statSync } from 'node:fs';
import { dirname, join, posix, relative } from 'node:path';
import { fileURLToPath } from 'node:url';
import { mermaidPlugin } from './mermaid.mjs';

const site = join(dirname(fileURLToPath(import.meta.url)), '..');
const repo = join(site, '..');
const content = join(site, 'src/content/docs');
const github = 'https://github.com/ReyemTech/axle';

// The docs/ path a synced page came from: docs.md was README.md. The home page (index.mdx)
// is not from docs/ and uses absolute links only, so it has none.
export function sourcePath(file) {
  const p = relative(content, file).split('\\').join('/');
  if (p === 'index.mdx') return null;
  return `docs/${p === 'docs.md' ? 'README.md' : p}`;
}

const published = (p) =>
  p.startsWith('docs/') && !/^docs\/(superpowers|assets)\//.test(p) && p !== 'docs/claude-code-setup.md';

export function rewrite(url, from) {
  if (!url || /^[a-z][a-z0-9+.-]*:/i.test(url) || url.startsWith('#') || url.startsWith('/')) return url;
  const at = url.search(/[?#]/);
  const [path, hash] = at < 0 ? [url, ''] : [url.slice(0, at), url.slice(at)];
  if (!path) return url;
  const target = posix.normalize(posix.join(posix.dirname(from), decodeURI(path)));
  if (target.startsWith('../')) throw new Error(`${from}: link ${url} leaves the repository`);
  if (published(target) && target.endsWith('.md')) {
    const page = target === 'docs/README.md'
      ? 'docs/'
      : target.slice('docs/'.length).replace(/(^|\/)README\.md$/, '$1').replace(/\.md$/, '/');
    return `/${page}${hash}`;
  }
  if (target.startsWith('docs/images/')) return `/${target.slice('docs/'.length)}${hash}`;
  const disk = join(repo, target);
  if (!existsSync(disk)) throw new Error(`${from}: link ${url} names ${target}, which does not exist`);
  const kind = statSync(disk).isDirectory() ? 'tree' : 'blob';
  return `${github}/${kind}/main/${encodeURI(target)}${hash}`;
}

const rewriteHtml = (html, from) =>
  html
    .replace(/\b(src)="([^"]*)"/g, (_, attr, v) => `${attr}="${rewrite(v, from)}"`)
    .replace(/\b(srcset)="([^"]*)"/g, (_, attr, v) =>
      `${attr}="${v.split(',').map((part) => part.trim().replace(/^\S+/, (u) => rewrite(u, from))).join(', ')}"`,
    );

// A Sätteri mdast plugin (Astro's default Markdown processor), so it runs before every
// hast plugin, the links validator included: the validator sees the rewritten links.
export function repoLinksPlugin({ fileURL }) {
  const file = fileURL && fileURLToPath(fileURL);
  if (!file?.startsWith(content)) return null;
  const from = sourcePath(file);
  if (!from) return null;
  const url = (node, ctx) => ctx.setProperty(node, 'url', rewrite(node.url, from));
  return {
    name: 'repo-links',
    link: url,
    definition: url,
    image: url,
    html: (node, ctx) => ctx.setProperty(node, 'value', rewriteHtml(node.value, from)),
  };
}

// Registers the plugins on the configured Sätteri processor without importing it.
export default function repoLinks() {
  return {
    name: 'repo-links',
    hooks: {
      'astro:config:setup'({ config }) {
        const plugins = config.markdown.processor?.options?.mdastPlugins;
        if (!Array.isArray(plugins)) throw new Error('repo-links needs the Sätteri Markdown processor');
        plugins.push(repoLinksPlugin, mermaidPlugin);
      },
    },
  };
}
