import fs from 'node:fs';
import http from 'node:http';
import net from 'node:net';
import path from 'node:path';
import { createRequire } from 'node:module';
import { randomBytes, randomUUID } from 'node:crypto';
import { once } from 'node:events';
import { spawn } from 'node:child_process';
import { setTimeout as delay } from 'node:timers/promises';
import { isDeepStrictEqual as equal } from 'node:util';
import {
  blocked, candidate, check, digest, env, files, guard, hash, identity, local, marker, plain, read,
  reason, repo, revision, safe, tool, validate, windows, write,
} from './safety.mjs';
import { reconcile } from './reconcile-ui.mjs';

const host = [127, 0, 0, 1].join('.');
const stub = host + ':1';
const dependencies = { model: 'http://' + stub, onebot: 'http://' + stub, onebot_ws: 'ws://' + stub };
const secret = () => randomBytes(32).toString('hex');
export const group = 4201;
export const conversation = 'group:' + group;
const owner = 8808;
const file = (s, name) => path.join(s.runtimeRoot, name);
export const consoleOrigin = s => 'http://' + host + ':' + s.port;
export const canonical = s => 'http://her.localhost:' + s.port;

const require = createRequire(import.meta.url);
function discover(browser) {
  const modulePath = path.join(repo, 'her/tests/ui/node_modules/playwright');
  let chromium;
  if (fs.existsSync(modulePath)) {
    const entry = fs.realpathSync.native(require.resolve(modulePath));
    check(path.dirname(entry) === fs.realpathSync.native(modulePath), 'Unexpected Playwright entry');
    try { chromium = require(entry).chromium; }
    catch { blocked('Playwright dependencies are incomplete'); }
  }
  const choices = {
    chromium: chromium?.executablePath(),
    chrome: windows ? 'C:/Program Files/Google/Chrome/Application/chrome.exe' : '/usr/bin/google-chrome',
    edge: windows ? 'C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe' : '/usr/bin/microsoft-edge',
  };
  const order = ['auto', 'chromium'].includes(browser) ? Object.keys(choices) : [browser];
  const selected = order.find(id => choices[id] && fs.existsSync(local(choices[id])));
  const executablePath = selected ? tool(choices[selected]) : null;
  const info = { playwright: Boolean(chromium), selected: selected ?? null, executablePath };
  return { chromium, info };
}

function manifest(s) {
  const { password, consoleToken, ...fields } = s;
  return { ...fields, secretDigest: hash(password + ':' + consoleToken) };
}

function save(s) {
  const record = manifest(s);
  write(path.join(s.runDir, marker), record);
  write(path.join(s.evidenceDir, 'manifest.json'), record);
  write(s.statePath, s);
}

function owned(s) {
  validate(s);
  check(typeof s.runId === 'string' && s.runId && typeof s.pendingLaunch === 'boolean' &&
    equal(read(path.join(s.runDir, marker)), manifest(s)) &&
    equal(read(path.join(s.evidenceDir, 'manifest.json')), manifest(s)), 'Ownership records disagree');
  check(!s.pendingLaunch, 'Unresolved pending launch, inspect the owned process before cleanup');
}

export function loadState(input) {
  const state = safe(input);
  const s = read(state);
  check(s.statePath === state, 'Unexpected state path');
  owned(s);
  return s;
}

async function reserve(port = 0) {
  const server = net.createServer(socket => socket.destroy());
  server.listen({ host, port, exclusive: true });
  await once(server, 'listening');
  const selected = server.address().port;
  await new Promise((resolve, reject) => server.close(err => err ? reject(err) : resolve()));
  return selected;
}

async function get(s, route, authenticated) {
  const headers = authenticated ? { 'x-console-token': s.consoleToken } : { Host: new URL(canonical(s)).host };
  return new Promise((resolve, reject) => {
    const req = http.get({ host, port: s.port, path: route, headers, agent: false,
      signal: AbortSignal.timeout(12000) }, res => {
      let raw = '';
      res.setEncoding('utf8');
      res.on('error', reject);
      res.on('data', chunk => { raw += chunk; });
      res.on('end', () => resolve({ status: res.statusCode, type: res.headers['content-type'], raw }));
    });
    req.on('error', reject);
  });
}

export async function api(s, route, authenticated = true, expected = 200) {
  const { status, raw } = await get(s, route, authenticated);
  check(status === expected, 'GET ' + route + ' expected ' + expected + ', got ' + status);
  const data = JSON.parse(raw);
  check(data && typeof data === 'object' && (expected >= 400 ? data.ok === false : data.ok !== false),
    'Invalid response from ' + route);
  return data;
}

async function health(s) {
  const h = await api(s, '/api/health', false);
  check(h.ok && h.pid === s.pid && h.port === s.port, 'Health PID or port mismatch');
}

export async function snapshot(s) {
  const status = await api(s, '/api/status');
  const settings = await api(s, '/api/settings');
  const auth = await api(s, '/api/auth/status', false);
  const mode = read(file(s, 'data/mode.json')).mode;
  check(status.ownerQQ === owner && mode === 'mimic' && status.mode === mode, 'Unexpected owner or mode');
  check(settings.ok && !settings.storeError && Array.isArray(settings.settings), 'Settings unavailable');
  const rows = new Map(settings.settings.map(row => [row.key, row.value]));
  const groups = rows.get('allow.groups');
  check(rows.size === settings.settings.length && Number(rows.get('ownerQQ')) === owner &&
    Array.isArray(groups) && groups.length === 1 && Number(groups[0]) === group &&
    rows.get('security.requirePasswordLocally') === true, 'Effective fixture settings mismatch');
  check(auth.authenticated === false && auth.requirePasswordLocally && typeof auth.passwordSet === 'boolean' &&
    auth.canonicalOrigin === canonical(s), 'Unexpected browser authentication settings');
  return { mode, settings: rows.size, admittedGroup: group, owner, passwordSet: auth.passwordSet,
    requirePasswordLocally: true };
}

async function inspect(s) {
  owned(s);
  candidate(s);
  check(s.creationTime && s.creationTime === identity(s, true), 'PID, creation time or listener mismatch');
  const cfg = read(file(s, 'config/config.json'));
  check(cfg.verifyRunId === s.runId && cfg.consolePort === s.port && cfg.settingsStoreRequired &&
    equal(read(file(s, 'dependencies.json')), dependencies) &&
    read(file(s, 'data/lifecycle/desired-state.json')).state === 'running', 'Unexpected runtime state');
  await health(s);
  const page = await get(s, '/', false);
  check(page.status === 200 && /^text\/html\b/i.test(page.type) && /<html\b/i.test(page.raw) &&
    page.raw.includes('id="root"') && /<script\b[^>]*src="\/assets\//.test(page.raw),
  'Embedded UI missing or placeholder, rebuild with HER_REQUIRE_UI_DIST=1');
  return snapshot(s);
}

export async function doctor(s) {
  const report = { runId: s.runId, pid: s.pid, port: s.port, creationTime: s.creationTime,
    executableSha256: s.executableSha256, status: 'fail' };
  try {
    report.backend = await inspect(s);
    report.embedded = report.listenerOwned = true;
    const catalogue = reconcile();
    check(catalogue.total === 154 && !catalogue.unmapped.length, 'Catalogue drift');
    report.functions = catalogue.total;
    const browser = discover(s.browser);
    report.browser = browser.info;
    if (!browser.chromium) blocked('Playwright missing under her/tests/ui/node_modules');
    if (!browser.info.executablePath) blocked('No selected browser executable available');
    report.status = 'pass';
    return { report, ...browser };
  } catch (e) {
    report.reason = reason(e);
    if (e.blocked) report.status = 'blocked';
    throw e;
  } finally {
    write(path.join(s.evidenceDir, 'doctor.json'), report);
  }
}

function seed(s) {
  for (const dir of ['config', 'data/lifecycle', 'data/logs', 'resources/audio', 'user/dsh', 'backups']) {
    fs.mkdirSync(file(s, dir), { recursive: true, mode: 0o700 });
  }
  write(file(s, 'dependencies.json'), dependencies);
  write(file(s, 'config/config.json'), {
    verifyRunId: s.runId, ownerQQ: owner, consoleToken: s.consoleToken, consolePort: s.port,
    security: { requirePasswordLocally: true }, allow: { private: [owner], groups: [group] },
    rollout: { enabled: true, rustGroups: [conversation] },
    socialV2: { sticker: { enabled: false }, voice: { enabled: false } },
    harness: { routes: [{ id: 'primary', model: 'fixture' }] },
    slang: { enabled: false }, backup: { dir: 'backups', includeState: true }, time: { zone: 'UTC' },
  });
  write(file(s, 'data/mode.json'), { mode: 'mimic', closedAgentPreset: '' });
  write(file(s, 'data/social-v2.json'), { paused: false, conversations: {
    [conversation]: { agentToken: secret(), unread: [], recentMessages: [], wakeTimes: [], sendTimes: [] },
  } });
  write(file(s, 'data/lifecycle/desired-state.json'),
    { v: 1, state: 'running', by: 'verify-her-ui', reason: s.runId, at: Date.now(), revision: 1 });
}

async function stop(s) {
  if (s.pid == null) {
    check(s.creationTime === null, 'Incomplete PID record');
    return;
  }
  check(s.creationTime, 'Missing creation time');
  const current = identity(s);
  if (!current) return;
  check(current === s.creationTime, 'Reused PID, refusing termination');
  try { process.kill(s.pid, 'SIGTERM'); }
  catch (e) { if (e.code !== 'ESRCH') throw e; }
  for (let n = 0; n < 40; n++) {
    await delay(150);
    if (!identity(s)) return;
  }
  check(false, 'Owned process still present');
}

async function start(s) {
  const exe = candidate(s);
  const options = { cwd: s.runDir, env: env(s), detached: true, windowsHide: true, stdio: 'ignore' };
  const args = ['--runtime-root', s.runtimeRoot, '--console-serve', '--console-port', String(s.port)];
  s.pendingLaunch = true;
  save(s);
  let child;
  try {
    child = spawn(exe, args, options);
    await once(child, 'spawn'); // Rejects on the pre-spawn error event.
  } catch (e) {
    s.pendingLaunch = false;
    save(s);
    throw e;
  }
  child.unref();
  s.pid = child.pid;
  save(s);
  const exited = () => child.exitCode !== null || child.signalCode !== null;
  for (let i = 0; i < 4 && !exited(); i++) {
    try { s.creationTime = identity(s); }
    catch (e) { if (i === 3 && !exited()) throw e; }
    if (s.creationTime) break;
    await delay(150);
  }
  if (exited()) {
    s.pid = s.creationTime = null;
    s.pendingLaunch = false;
    save(s);
    check(false, 'Console exited at launch');
  }
  check(s.creationTime, 'Unverified launch, pendingLaunch retained');
  s.pendingLaunch = false;
  try {
    save(s);
    for (let n = 0; n < 100 && !exited(); n++) {
      try { await health(s); return; }
      catch (e) { if (!['ECONNREFUSED', 'ECONNRESET'].includes(e.code)) throw e; }
      await delay(150);
    }
    check(false, 'Console startup failed');
  } catch (e) {
    await stop(s);
    throw e;
  }
}

export async function launch(opts) {
  const runDir = safe(opts['run-dir']);
  const s = {
    runId: randomUUID(), platform: process.platform, fixtureProfile: 'configured', runDir,
    runtimeRoot: path.join(runDir, 'runtime'), installRoot: path.join(runDir, 'install'),
    evidenceDir: safe(opts['evidence-dir']), statePath: safe(opts.state ?? path.join(runDir, 'state.json')),
    cli: tool(opts.cli), commit: opts.commit ?? revision(), browser: opts.browser ?? 'auto',
    password: secret(), consoleToken: secret(), pid: null, creationTime: null, pendingLaunch: false,
  };
  validate(s);
  check(/^[a-f0-9]{7,64}$/i.test(s.commit), 'Supply a hexadecimal commit');
  check(['auto', 'chromium', 'chrome', 'edge'].includes(s.browser), 'Use run.mjs for WebView2');
  s.browserInfo = discover(s.browser).info;
  s.executableSha256 = digest(s.cli);
  for (const dir of [runDir, s.evidenceDir]) {
    check(!fs.existsSync(dir) || fs.readdirSync(dir).length === 0, 'Use fresh empty directories');
  }
  if (!['win32', 'linux'].includes(s.platform)) blocked('Use Windows or Linux');
  guard(s);
  for (const dir of [runDir, s.evidenceDir, s.installRoot, path.join(runDir, 'home'), path.join(runDir, 'tmp')]) {
    fs.mkdirSync(dir, { recursive: true, mode: 0o700 });
  }
  s.port = await reserve();
  // Exclusive creation keeps a concurrent launcher from claiming either tree.
  for (const p of [path.join(runDir, marker), path.join(s.evidenceDir, 'manifest.json')]) {
    fs.writeFileSync(plain(p), JSON.stringify(manifest(s)) + '\n', { flag: 'wx', mode: 0o600 });
  }
  save(s);
  seed(s);
  await start(s);
  try {
    const backend = await inspect(s);
    return { runId: s.runId, state: s.statePath, port: s.port, browser: s.browserInfo, backend };
  } catch (e) {
    await stop(s);
    throw e;
  }
}

export async function cleanup(s) {
  const receipt = { runId: s.runId, pid: s.pid, creationTime: s.creationTime, port: s.port, ok: false };
  try {
    owned(s);
    files(s.runDir, s.runId);
    const retained = files(s.evidenceDir).filter(p => /^(proof\.json|.*\.png)$/i.test(path.basename(p)))
      .map(p => [p, digest(p)]);
    await stop(s);
    await reserve(s.port);
    owned(s);
    files(s.runDir, s.runId);
    fs.rmSync(s.runDir, { recursive: true, maxRetries: 5, retryDelay: 200 });
    receipt.removed = !fs.existsSync(s.runDir);
    receipt.processGone = !s.pid || !identity(s);
    await reserve(s.port);
    receipt.portFree = true;
    receipt.proofs = retained.filter(([p]) => /proof\.json$/i.test(p)).length;
    receipt.screenshots = retained.length - receipt.proofs;
    receipt.preserved = retained.every(([p, sha]) => digest(plain(p)) === sha);
    check(receipt.removed && receipt.processGone && receipt.preserved, 'Incomplete cleanup');
    receipt.ok = true;
    return receipt;
  } catch (e) {
    receipt.reason = reason(e);
    throw e;
  } finally {
    write(path.join(s.evidenceDir, 'cleanup.json'), receipt);
  }
}
