// Render film/index.html to a video, a frame at a time, with nothing to install:
// Chrome is driven over its debugging port, and frames are piped to ffmpeg.
//
//   node film/render.mjs                 the whole film, to film/out/owl-film.mp4
//   node film/render.mjs --stills 3,30   one picture at each time, to film/out/
import { spawn } from 'node:child_process';
import { mkdtempSync, writeFileSync, mkdirSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const here = dirname(fileURLToPath(import.meta.url));
const out = join(here, 'out');
mkdirSync(out, { recursive: true });
const FPS = 30, PORT = 9337;
const stillsAt = process.argv.includes('--stills') ? process.argv[process.argv.indexOf('--stills') + 1].split(',').map(Number) : null;

const chrome = spawn('/Applications/Google Chrome.app/Contents/MacOS/Google Chrome', [
  '--headless=new', `--remote-debugging-port=${PORT}`, `--user-data-dir=${mkdtempSync(join(tmpdir(), 'owl-film-'))}`,
  '--window-size=1920,1080', '--hide-scrollbars', '--force-device-scale-factor=1', '--allow-file-access-from-files',
  `file://${join(here, 'index.html')}?render`,
], { stdio: 'ignore' });

const sleep = ms => new Promise(done => setTimeout(done, ms));
let target;
for (let tries = 0; tries < 50 && !target; tries++) {
  await sleep(200);
  try { target = (await (await fetch(`http://127.0.0.1:${PORT}/json`)).json()).find(page => page.type === 'page'); } catch {}
}
if (!target) { chrome.kill(); throw new Error('Chrome did not start'); }

const socket = new WebSocket(target.webSocketDebuggerUrl);
await new Promise(open => socket.addEventListener('open', open));
let next = 0; const waiting = new Map();
socket.addEventListener('message', event => { const message = JSON.parse(event.data); if (waiting.has(message.id)) { waiting.get(message.id)(message); waiting.delete(message.id); } });
const send = (method, params = {}) => new Promise(answer => { const id = ++next; waiting.set(id, answer); socket.send(JSON.stringify({ id, method, params })); });
const run = async expression => (await send('Runtime.evaluate', { expression, returnByValue: true })).result?.result?.value;

await send('Emulation.setDeviceMetricsOverride', { width: 1920, height: 1080, deviceScaleFactor: 1, mobile: false });
for (let tries = 0; tries < 100 && !(await run('window.READY === true')); tries++) await sleep(100);
const duration = await run('window.DURATION');

const frame = async (t, format = 'jpeg') => {
  await run(`setTime(${t})`);
  const shot = await send('Page.captureScreenshot', format === 'png' ? { format } : { format, quality: 93 });
  return Buffer.from(shot.result.data, 'base64');
};

if (stillsAt) {
  for (const t of stillsAt) writeFileSync(join(out, `still-${String(t).padStart(5, '0')}.png`), await frame(t, 'png'));
  console.log(`${stillsAt.length} stills in ${out}`);
} else {
  const file = join(out, 'owl-film.mp4');
  const ffmpeg = spawn('ffmpeg', ['-y', '-loglevel', 'error', '-f', 'image2pipe', '-framerate', String(FPS), '-c:v', 'mjpeg', '-i', '-',
    '-c:v', 'libx264', '-preset', 'medium', '-crf', '17', '-pix_fmt', 'yuv420p', '-movflags', '+faststart', file], { stdio: ['pipe', 'inherit', 'inherit'] });
  const frames = Math.round(duration * FPS);
  for (let n = 0; n < frames; n++) {
    const image = await frame(n / FPS);
    if (!ffmpeg.stdin.write(image)) await new Promise(drained => ffmpeg.stdin.once('drain', drained));
    if (n % 600 === 0) console.log(`${n} of ${frames} frames`);
  }
  ffmpeg.stdin.end();
  await new Promise(closed => ffmpeg.on('close', closed));
  console.log(`${frames} frames, ${duration} seconds: ${file}`);
}
socket.close(); chrome.kill();
process.exit(0);
