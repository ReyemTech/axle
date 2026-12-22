import assert from 'node:assert/strict';
import { test } from 'node:test';
import { render, replaceBlock, summarize } from './stats.mjs';

const now = new Date('2026-12-22T12:00:00Z');
const pulls = [
  { head: 'feat/axl-0123abcd-x', merged_at: '2026-12-21T10:00:00Z' },
  { head: 'fix/typo', merged_at: '2026-12-01T10:00:00Z' },
  { head: 'release-plz-2026-12-20T00-00-00Z', merged_at: '2026-12-20T00:00:00Z' },
  { head: 'feat/axl-89abcdef-old', merged_at: '2026-11-20T00:00:00Z' }, // before since
  { head: 'axl-nothex1-x', merged_at: '2026-12-21T00:00:00Z' },
];
const releases = [{ published_at: '2026-12-20T01:00:00Z' }, { published_at: '2026-11-01T00:00:00Z' }, { published_at: null }];

test('counts merged PRs, task branches and releases since the start', () => {
  const s = summarize(pulls, releases, now);
  assert.equal(s.as_of, '2026-12-22 12:00 UTC');
  assert.equal(s.merged_prs, 3);
  assert.equal(s.release_prs, 1);
  assert.equal(s.on_axle_task_branch, 1);
  assert.equal(s.merged_last_7d, 2);
  assert.equal(s.releases, 1);
  assert.ok(s.queries.every((q) => q.startsWith('gh api')));
});

test('replaces only the marked block, and refuses a file without one', () => {
  const block = render(summarize(pulls, releases, now));
  const md = 'top\n<!-- stats:start -->\nold\n<!-- stats:end -->\nbottom\n';
  const out = replaceBlock(md, block);
  assert.equal(out, `top\n${block}\nbottom\n`);
  assert.equal(replaceBlock(out, block), out);
  assert.match(block, /\*\*3\*\* pull requests merged since 2026-11-27 \(release PRs excluded\), \*\*1\*\* of them/);
  assert.match(block, /as of 2026-12-22/);
  assert.throws(() => replaceBlock('no markers', block), /no <!-- stats:start -->/);
});
