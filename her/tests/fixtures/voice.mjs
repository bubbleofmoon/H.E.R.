// Local-only voice helper fixture for supervisor_dependencies E2E tests. Never handles audio.
import http from 'node:http';
import fs from 'node:fs';
const cfg = JSON.parse(fs.readFileSync(new URL('./fixture.json', import.meta.url)));
fs.appendFileSync(new URL('./attempts', import.meta.url), process.pid + '\n');
const offlineFile = new URL('./offline', import.meta.url);
let offline = fs.existsSync(offlineFile);
const server = http.createServer((req, res) => {
  if (req.url !== '/v1/health' || req.method !== 'GET') {
    res.writeHead(404, { 'Content-Length': 0, 'Connection': 'close' });
    res.end();
    return;
  }
  fs.appendFileSync(new URL('./probes', import.meta.url), 'probe\n');
  const mode = fs.existsSync(new URL('./mode', import.meta.url))
    ? fs.readFileSync(new URL('./mode', import.meta.url), 'utf8').trim()
    : 'ready';
  if (mode === 'timeout') return;
  if (mode === 'redirect') {
    res.writeHead(302, {
      'Location': `http://127.0.0.1:${cfg.port}/other`,
      'Content-Length': 0,
      'Connection': 'close',
    });
    res.end();
    return;
  }
  let status = 200;
  let payload = { ok: true, ready: true };
  if (mode === 'not-ready') {
    payload = { ok: true, ready: false };
  } else if (mode === 'ok-only') {
    payload = { ok: true };
  } else if (mode !== 'ready') {
    status = Number(mode) || 503;
    payload = { ok: false };
  }
  const body = JSON.stringify(payload);
  res.writeHead(status, {
    'Content-Type': 'application/json',
    'Content-Length': Buffer.byteLength(body),
    'Connection': 'close',
  });
  res.end(body);
});
function listen() {
  server.listen({ port: cfg.port, host: '127.0.0.1' }, () => {
    fs.writeFileSync(new URL('./listening', import.meta.url), 'ready');
  });
}
function updateListener() {
  const shouldBeOffline = fs.existsSync(offlineFile);
  if (offline === shouldBeOffline) return;
  offline = shouldBeOffline;
  if (offline) server.close();
  else listen();
}
if (!offline) listen();
setInterval(updateListener, 20);
setTimeout(() => process.exit(0), 300000).unref();
