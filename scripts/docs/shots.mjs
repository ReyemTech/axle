// Takes the docs screenshots and the demo GIF from a throwaway server that
// scripts/docs/demo-seed.sh starts and seeds. Never point it at a real server.
//
//   npx -y -p playwright@1.65.1 node scripts/docs/shots.mjs
//
// Needs Playwright with its Chromium (from npx; not a dependency of the repository; pick the
// version whose browser `npx playwright install` already fetched), and
// ffmpeg and cwebp on PATH. AXL and DEMO_DIR are passed on to demo-seed.sh. Writes into
// docs/images/: needs-you, pipeline-board, pipeline-task, chat-activity and chat-mobile, each
// -light.webp and -dark.webp, and demo-light.gif and demo-dark.gif with -poster.webp stills.
import { execFileSync, spawn } from 'node:child_process';
import { mkdtempSync, readFileSync, readdirSync, rmSync, statSync } from 'node:fs';
import { createRequire } from 'node:module';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const repo = join(dirname(fileURLToPath(import.meta.url)), '../..');
const out = join(repo, 'docs/images');
const seed = join(repo, 'scripts/docs/demo-seed.sh');
const demoDir = process.env.DEMO_DIR ?? join(tmpdir(), 'axl-demo');
const env = { ...process.env, DEMO_DIR: demoDir };
const MAX_GIF = 1.5 * 1024 * 1024;

// npx puts its package's node_modules/.bin first on PATH; load Playwright from there.
const bin = process.env.PATH.split(':').find((p) => p.includes('_npx') && p.endsWith('node_modules/.bin'));
if (!bin) throw new Error('run this through: npx -y -p playwright@1.65.1 node scripts/docs/shots.mjs');
const { chromium } = createRequire(join(bin, '..', 'x.js'))('playwright');

const run = (...args) => execFileSync('bash', [seed, ...args], { env, stdio: 'inherit' });
const tmp = mkdtempSync(join(tmpdir(), 'axl-shots-'));
const webp = (png, name) => execFileSync('cwebp', ['-quiet', '-q', '82', png, '-o', join(out, name)]);

// A new server with the base data; each GIF starts from one, so both play the same beats.
let url;
const fresh = () => {
  run('stop');
  run('start');
  run('base');
  url = readFileSync(join(demoDir, 'env'), 'utf8').match(/^URL=(.*)$/m)[1];
};
const browser = await chromium.launch();
try {
  for (const scheme of ['light', 'dark']) await gif(scheme);
  for (const scheme of ['light', 'dark']) await stills(scheme);
} finally {
  await browser.close();
  run('stop');
  rmSync(tmp, { recursive: true, force: true });
}

// The board while the two demo beats run: frames every 500 ms, then a palette GIF.
async function gif(scheme) {
  fresh();
  const page = await browser.newPage({ viewport: { width: 1280, height: 760 }, colorScheme: scheme });
  await page.goto(`${url}/ui/board?project=github.com/acme/web-app`);
  await page.waitForTimeout(1000);
  const frames = join(tmp, `frames-${scheme}`);
  execFileSync('mkdir', ['-p', frames]);
  const beats = spawn('bash', ['-c', `PAUSE=1.5 bash "${seed}" beat1 && PAUSE=1.5 bash "${seed}" beat2`], {
    env,
    stdio: 'ignore',
  });
  const done = new Promise((r) => beats.on('exit', r));
  let ended = false;
  done.then(() => (ended = true));
  let n = 0;
  for (let tail = 0; tail < 6; ) {
    await page.screenshot({ path: join(frames, `${String(n++).padStart(4, '0')}.png`) });
    await page.waitForTimeout(500);
    if (ended) tail++;
  }
  await page.close();
  const name = `demo-${scheme}.gif`;
  for (const width of [960, 800, 640]) {
    execFileSync('ffmpeg', ['-loglevel', 'error', '-y', '-framerate', '2', '-i', join(frames, '%04d.png'),
      '-vf', `scale=${width}:-1:flags=lanczos,split[a][b];[a]palettegen=max_colors=96[p];[b][p]paletteuse=dither=none`,
      join(out, name)]);
    if (statSync(join(out, name)).size <= MAX_GIF) break;
  }
  const last = readdirSync(frames).sort().at(-1);
  webp(join(frames, last), `demo-${scheme}-poster.webp`);
  console.log(`${name}: ${n} frames, ${(statSync(join(out, name)).size / 1024).toFixed(0)} KiB`);
}

async function stills(scheme) {
  const desk = await browser.newPage({ viewport: { width: 1440, height: 900 }, colorScheme: scheme });
  const shot = async (page, name, fullPage = false) => {
    await page.waitForTimeout(800);
    const png = join(tmp, `${name}-${scheme}.png`);
    await page.screenshot({ path: png, fullPage });
    webp(png, `${name}-${scheme}.webp`);
  };
  await desk.goto(`${url}/ui/needs`);
  await shot(desk, 'needs-you');
  await desk.goto(`${url}/ui/board?project=github.com/acme/api`);
  await shot(desk, 'pipeline-board');
  await desk.getByRole('link', { name: /Upgrade the date library/ }).first().click();
  await desk.waitForURL(/\/ui\/tasks\//);
  await shot(desk, 'pipeline-task');
  await desk.goto(`${url}/ui/activity`);
  await desk.getByText('Cookie name').first().click();
  await desk.getByRole('button', { name: 'Keep the old name' }).first().waitFor();
  await shot(desk, 'chat-activity');
  await desk.close();

  const phone = await browser.newPage({ viewport: { width: 390, height: 844 }, colorScheme: scheme, isMobile: true, hasTouch: true });
  await phone.goto(`${url}/ui/chat`);
  await phone.getByRole('link', { name: /claude-code/ }).first().click();
  await phone.waitForURL(/\/ui\/chat\/.+/);
  await shot(phone, 'chat-mobile');
  await phone.close();
}
