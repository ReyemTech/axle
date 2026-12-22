import assert from 'node:assert/strict';
import { test } from 'node:test';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { rewrite, sourcePath } from './repo-links.mjs';
import { mermaidPlugin } from './mermaid.mjs';

test('rewrites repository links', () => {
  assert.equal(rewrite('web-ui.md#settings', 'docs/delivery.md'), '/web-ui/#settings');
  assert.equal(rewrite('../cli.md', 'docs/deploy/local.md'), '/cli/');
  assert.equal(rewrite('README.md', 'docs/faq.md'), '/docs/');
  assert.equal(rewrite('../README.md', 'docs/use-cases/plan-gate.md'), '/docs/');
  assert.equal(rewrite('images/board-light.webp', 'docs/web-ui.md'), '/images/board-light.webp');
  assert.equal(rewrite('../ROADMAP.md#6-later', 'docs/faq.md'), 'https://github.com/ReyemTech/axle/blob/main/ROADMAP.md#6-later');
  assert.equal(rewrite('superpowers/specs/2026-12-01-autonomy-design.md', 'docs/cli.md'),
    'https://github.com/ReyemTech/axle/blob/main/docs/superpowers/specs/2026-12-01-autonomy-design.md');
  assert.equal(rewrite('../../deploy/helm/axle', 'docs/deploy/kubernetes.md'), 'https://github.com/ReyemTech/axle/tree/main/deploy/helm/axle');
  assert.equal(rewrite('#x', 'docs/faq.md'), '#x');
  assert.equal(rewrite('https://example.com/a.md', 'docs/faq.md'), 'https://example.com/a.md');
  assert.throws(() => rewrite('nope.txt', 'docs/faq.md'), /does not exist/);
});

test('maps synced pages back to docs/', () => {
  const content = join(fileURLToPath(new URL('.', import.meta.url)), 'content/docs');
  assert.equal(sourcePath(join(content, 'docs.md')), 'docs/README.md');
  assert.equal(sourcePath(join(content, 'use-cases/remote-chat.md')), 'docs/use-cases/remote-chat.md');
  assert.equal(sourcePath(join(content, 'index.mdx')), null);
});

test('turns mermaid fences into escaped diagram blocks', () => {
  const plugin = mermaidPlugin();
  assert.deepEqual(plugin.code({ lang: 'mermaid', value: 'A --> B & "<C>"' }), {
    type: 'html',
    value: '<pre class="mermaid" data-pagefind-ignore>A --&gt; B &amp; "&lt;C&gt;"</pre>',
  });
  assert.equal(plugin.code({ lang: 'rust', value: 'fn x() {}' }), undefined);
});
