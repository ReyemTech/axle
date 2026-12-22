// Regenerates src/content/docs/ (and the copied assets) from the repository's docs/.
// docs/*.md stays the only source; everything written here is git-ignored.
import { cpSync, existsSync, mkdirSync, readFileSync, readdirSync, rmSync, writeFileSync } from 'node:fs';
import { dirname, join, relative } from 'node:path';
import { fileURLToPath } from 'node:url';

const site = join(dirname(fileURLToPath(import.meta.url)), '..');
const repo = join(site, '..');
const docs = join(repo, 'docs');
const out = join(site, 'src/content/docs');

// Not published: design records, brand assets and the moved stub.
const skipped = (p) => p.startsWith('superpowers/') || p.startsWith('assets/') || p === 'claude-code-setup.md';

function* markdown(dir) {
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    const full = join(dir, entry.name);
    if (entry.isDirectory()) yield* markdown(full);
    else if (entry.name.endsWith('.md')) yield relative(docs, full).split('\\').join('/');
  }
}

rmSync(out, { recursive: true, force: true });
for (const p of markdown(docs)) {
  if (skipped(p)) continue;
  const text = readFileSync(join(docs, p), 'utf8');
  const [first, ...rest] = text.split('\n');
  if (!first.startsWith('# ')) throw new Error(`docs/${p}: line 1 must be "# Title"`);
  const title = first.slice(2).replaceAll('`', '').trim();
  const front = [
    '---',
    `title: ${JSON.stringify(title)}`,
    `editUrl: https://github.com/ReyemTech/axle/edit/main/docs/${p}`,
    '---',
  ].join('\n');
  // docs/README.md is the docs index at /docs/; the site's / is the home page below.
  const target = join(out, p === 'README.md' ? 'docs.md' : p);
  mkdirSync(dirname(target), { recursive: true });
  writeFileSync(target, `${front}\n${rest.join('\n')}`);
}

// The home page: src/home/index.mdx with {{stats.<key>}} filled from docs/data/axle-stats.json.
// Without that file the proof row (between the proof markers) is left out.
const statsFile = join(docs, 'data/axle-stats.json');
let home = readFileSync(join(site, 'src/home/index.mdx'), 'utf8');
if (existsSync(statsFile)) {
  const stats = JSON.parse(readFileSync(statsFile, 'utf8'));
  home = home.replace(/\{\{stats\.(\w+)\}\}/g, (_, k) => {
    if (!(k in stats)) throw new Error(`src/home/index.mdx: docs/data/axle-stats.json has no ${k}`);
    return String(stats[k]);
  });
} else {
  home = home.replace(/\{\/\* proof:start \*\/\}[\s\S]*?\{\/\* proof:end \*\/\}\n?/, '');
}
if (home.includes('{{stats.')) throw new Error('src/home/index.mdx: a {{stats.…}} token outside the proof row');
writeFileSync(join(out, 'index.mdx'), home);

const copy = (from, to) => {
  rmSync(join(site, to), { recursive: true, force: true });
  cpSync(join(repo, from), join(site, to), { recursive: true });
};
copy('docs/images', 'public/images');
copy('static/brand/favicon.svg', 'public/favicon.svg');
copy('static/fonts/manrope-latin.woff2', 'public/fonts/manrope-latin.woff2');
copy('docs/assets/axle-horizontal-color.svg', 'src/assets/axle-horizontal-color.svg');
copy('docs/assets/axle-horizontal-reversed.svg', 'src/assets/axle-horizontal-reversed.svg');
copy('static/brand/reyem-tech-official-light.svg', 'public/brand/reyem-tech-official-light.svg');
copy('static/brand/reyem-tech-official-dark.svg', 'public/brand/reyem-tech-official-dark.svg');
