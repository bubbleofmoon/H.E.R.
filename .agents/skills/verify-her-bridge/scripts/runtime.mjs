import fs from 'node:fs';
import path from 'node:path';
import net from 'node:net';
import http from 'node:http';
import { randomBytes, randomUUID } from 'node:crypto';
import { fileURLToPath } from 'node:url';
import { once } from 'node:events';
import { setTimeout as delay } from 'node:timers/promises';
import { isDeepStrictEqual as equal } from 'node:util';
import { alive, blocked, candidate, check, digest, env, files, guard, hash, identity, marker, overlaps, physical, plain,
  read, reason, revision, safe, start, stop, tool, write } from './safety.mjs';

const host = '127.0.0.1';
const secret = () => randomBytes(32).toString('hex');
const repo = fileURLToPath(new URL('../../../../', import.meta.url));
const server = fileURLToPath(new URL('./fake-world-server.mjs', import.meta.url));
export const file = (s, name) => path.join(s.runtimeRoot, name);
const input = s => path.join(s.runDir, 'world-input.json');
const roles = ['mcp', 'live', 'console', 'world'];
const validPort = p => Number.isInteger(p) && p > 0 && p <= 65535;
const manifest = ({ consoleKey, control, ...s }) => s;
export const evidence = (s, name, data) => {
  const dest = plain(path.join(s.evidenceDir, name));
  check(dest.startsWith(s.evidenceDir + path.sep), 'Invalid evidence path');
  write(dest, data);
};
function checkRunAncestors(runDir) {
  for (let dir = path.dirname(runDir); ; dir = path.dirname(dir)) {
    const p = path.join(dir, 'manifest.json');
    if (fs.lstatSync(p, { throwIfNoEntry: false })) {
      try {
        const text = fs.readFileSync(p, 'utf8').replace(/^\uFEFF/, '');
        check(typeof JSON.parse(text)?.runId !== 'string', 'Run inside verification evidence');
      } catch (e) {
        if (!(e instanceof SyntaxError)) throw e;
      }
    }
    if (dir === path.dirname(dir)) break;
  }
}
function validate(s) {
  const r = safe(s.runDir);
  const e = safe(s.evidenceDir, true);
  const realRun = physical(r);
  const realRepo = physical(repo);
  check(!overlaps(r, repo) && !overlaps(e, repo) && !overlaps(realRun, realRepo) &&
    !overlaps(physical(e), realRepo), 'Run and evidence must be outside the checkout');
  for (const dir of new Set([r, realRun])) checkRunAncestors(dir);
  check(r === s.runDir && e === s.evidenceDir && !overlaps(r, e) && !overlaps(r, s.cli) &&
    !overlaps(e, s.cli) && !overlaps(r, server) && !overlaps(e, server), 'Run, evidence and tools must be disjoint');
  check(safe(s.statePath) === s.statePath && path.dirname(s.statePath) === r &&
    /^[a-z0-9_-]+\.json$/i.test(path.basename(s.statePath)) &&
    !/^(manifest|proof|world-input|world-ready)\.json$/i.test(path.basename(s.statePath)), 'Use a dedicated JSON state file in run root');
  check(s.installRoot === path.join(r, 'install') && s.runtimeRoot === path.join(r, 'runtime'), 'Invalid fixture roots');
  for (const dir of ['runtime', 'install', 'home', 'tmp']) plain(path.join(r, dir));
}
export function save(s) {
  write(s.statePath, s);
  write(path.join(s.runDir, marker), manifest(s));
  evidence(s, 'manifest.json', manifest(s));
}
function owned(s) {
  validate(s);
  check(s.runId && hash(s.control) === s.controlHash && hash(s.consoleKey) === s.consoleHash &&
    equal(read(path.join(s.runDir, marker)), manifest(s)) &&
    equal(read(path.join(s.evidenceDir, 'manifest.json')), manifest(s)), 'Ownership or state mismatch');
}
export function load(state, diagnostic = false) {
  const p = safe(state);
  const s = read(p);
  check(p === s.statePath, 'State path mismatch');
  validate(s);
  check(equal(read(path.join(s.evidenceDir, 'manifest.json')), manifest(s)), 'Manifest mismatch');
  if (!diagnostic) owned(s);
  return s;
}
export function session(s, key) {
  const token = read(file(s, 'data/social-v2.json')).conversations[key]?.agentToken;
  check(typeof token === 'string' && token.length >= 16, 'Missing agent binding');
  return token;
}
async function reserve(port = 0) {
  const srv = net.createServer(socket => socket.destroy());
  srv.listen(port, host);
  await once(srv, 'listening');
  const chosen = srv.address().port;
  await new Promise((resolve, reject) => srv.close(e => e ? reject(e) : resolve()));
  check(validPort(chosen), 'Invalid reservation');
  return chosen;
}
export async function until(work, failure, timeout = 30000) {
  const end = Date.now() + timeout;
  do {
    const result = await work();
    if (result) return result;
    await delay(150);
  } while (Date.now() < end);
  check(false, failure);
}
function request(port, route, headers, data) {
  check(validPort(port), 'Invalid port');
  if (data) {
    headers['Content-Type'] = 'application/json';
    headers['Content-Length'] = Buffer.byteLength(data);
  }
  return new Promise((resolve, reject) => {
    const req = http.request({ hostname: host, port, path: route, method: data ? 'POST' : 'GET',
      headers, signal: AbortSignal.timeout(8000), agent: false }, res => {
      let raw = '';
      res.setEncoding('utf8');
      res.on('data', c => { raw += c; });
      res.on('error', reject);
      res.on('end', () => {
        try {
          check(res.statusCode === 200, 'Loopback HTTP ' + res.statusCode + ' on ' + route.split('?')[0]);
          const result = JSON.parse(raw);
          check(result && result.ok !== false, 'Loopback service refusal');
          resolve(result);
        } catch (e) { reject(e); }
      });
    });
    req.on('error', reject);
    req.end(data);
  });
}
export function api(s, route, key) {
  check(route.startsWith('/api/'), 'Invalid console path');
  const headers = route === '/api/health' ? {} : { 'x-console-token': s.consoleKey };
  if (key) headers['x-agent-token'] = session(s, key);
  return request(s.port, route, headers);
}
export async function world(s, body = {}) {
  const reply = await request(s.ports.front, '/control', { 'x-bridge-control': s.control }, JSON.stringify(body));
  check(reply.pid === s.processes.world.pid && reply.runId === s.runId && equal(reply.ports, s.ports) &&
    reply.errors?.length === 0, 'Fake-world health or ownership error');
  return reply;
}
function deps(s) {
  const url = 'http://' + host + ':' + s.ports.front;
  return { model: url, onebot: url, onebot_ws: 'ws://' + host + ':' + s.ports.ws, voice: url, relay: url };
}
function seed(s, keys) {
  const d = deps(s);
  const root = s.runtimeRoot;
  for (const dir of ['config', 'data/logs', 'resources/audio', 'backups', 'user/dsh']) {
    fs.mkdirSync(plain(path.join(root, dir)), { recursive: true });
  }
  write(file(s, 'dependencies.json'), d);
  write(file(s, 'config/config.json'), {
    ackMessage: '', verifyRunId: s.runId, consolePort: s.port, consoleToken: s.consoleKey, ownerQQ: s.owner,
    allow: { groups: [s.group], private: [s.owner] }, rollout: { enabled: true, rustGroups: s.keys },
    snowluma: { accessToken: keys.gateway, httpUrl: d.onebot, wsUrl: d.onebot_ws },
    harness: { model: 'fixture-chat', summaries: false },
    socialV2: { sticker: { enabled: false }, voice: { enabled: false, tts: { enabled: false, endpoint: d.voice } },
      send: { firstGapEnabled: false, maxGapMs: 0 } }, slang: { enabled: false },
    voiceTranscription: { enabled: false, helper: d.voice }, time: { zone: 'UTC' },
  });
  write(file(s, 'data/mode.json'), { mode: s.mode, closedAgentPreset: '' });
  write(file(s, 'data/social-v2.json'), { paused: false, conversations: Object.fromEntries(s.keys.map(k =>
    [k, { agentToken: secret(), unread: [], recentMessages: [], wakeTimes: [], sendTimes: [] }])) });
  write(file(s, 'data/lifecycle/desired-state.json'),
    { v: 1, state: 'running', at: Date.now(), revision: 1, by: 'verify-her-bridge', reason: s.runId });
}
async function consoleHealth(s) {
  const h = await api(s, '/api/health');
  check(h.ok === true && h.pid === s.processes.console.pid && h.port === s.port, 'Console listener mismatch');
  return true;
}
async function gateway(s) {
  const w = await world(s);
  if (!w.loginSeen || w.opened !== 1 || w.connections !== 1) return false;
  const heartbeat = plain(file(s, 'data/rust-heartbeat-live.json'));
  const login = plain(file(s, 'data/identity.json'));
  if (!fs.existsSync(heartbeat) || !fs.existsSync(login)) return false;
  const h = read(heartbeat);
  const id = read(login);
  return h.pid === s.processes.live.pid && h.state === 'ready' && h.gatewayConnected === true &&
    h.live === true && equal(h.groups, s.keys) && Math.abs(Date.now() - h.ts) < 45000 &&
    id.userId === String(s.bot) && id.nickname === s.nickname;
}

export async function doctor(s) {
  const report = { runId: s.runId, status: 'fail', processes: s.processes, ok: false };
  try {
    owned(s);
    candidate(s);
    report.executableSha256 = s.executableSha256;
    check(!s.processes.mcp, 'Unfinished MCP child');
    for (const role of roles.slice(1)) alive(s.processes[role]);
    check(equal(read(file(s, 'dependencies.json')), deps(s)), 'Dependency mismatch');
    const config = read(file(s, 'config/config.json'));
    const desired = read(file(s, 'data/lifecycle/desired-state.json'));
    check(config.verifyRunId === s.runId && config.consolePort === s.port && desired.state === 'running' &&
      desired.reason === s.runId && config.settingsStoreRequired &&
      fs.statSync(plain(file(s, 'data/settings.db'))).size > 0, 'Fixture or migration mismatch');
    await consoleHealth(s);
    const status = await api(s, '/api/status');
    const settings = await api(s, '/api/settings');
    check(status.mode === s.mode && Number(status.ownerQQ) === s.owner && !settings.storeError &&
      settings.settings?.some(row => row.key === 'ownerQQ' && Number(row.value) === s.owner), 'Unexpected mode or owner');
    check(settings.settings.some(row => row.key === 'harness.apiKey' && row.isSet === true &&
      row.source === 'settings'), 'Model binding missing');
    const relay = await request(s.ports.front, '/v1/models', {});
    const voice = await request(s.ports.front, '/v1/health', {});
    check(relay.data?.some(row => row.id === 'fixture-chat') && voice.ready === true, 'Relay or voice fixture unavailable');
    check(await gateway(s), 'Gateway connection, heartbeat or bot identity missing');
    const prompt = await api(s, '/api/socialV2/prompt?key=' + encodeURIComponent(s.keys[0]));
    check(prompt.self?.nickname === s.nickname && prompt.self.userId === String(s.bot), 'Prompt identity mismatch');
    for (const key of s.keys) session(s, key);
    Object.assign(report, { status: 'pass', ok: true, mode: status.mode, gatewayConnected: true,
      bot: s.bot, settings: settings.settings.length, errors: [] });
    return report;
  } catch (e) {
    report.status = e.blocked ? 'blocked' : 'fail';
    report.errors = [reason(e)];
    throw e;
  } finally { evidence(s, 'doctor.json', report); }
}

export function args(s, flag) {
  check(validPort(s.port), 'Console port required');
  return ['--runtime-root', s.runtimeRoot, flag, '--console-port', String(s.port)];
}
async function service(s, role, argv) {
  s.pendingLaunch = { role, startedAt: Date.now() };
  save(s);
  let started;
  try {
    started = await start(s, role, argv);
  } catch (e) {
    if (e.childExited || e.spawnFailed) {
      delete s.pendingLaunch;
      save(s);
    }
    throw e;
  }
  const { proc, child } = started;
  s.processes[role] = proc;
  delete s.pendingLaunch;
  try { save(s); } catch (e) { await stop(proc); throw e; }
  return child;
}
async function consoleStart(s) {
  for (let i = 0; i < 3; i++) {
    if (i) {
      s.port = await reserve();
      const p = file(s, 'config/config.json');
      write(p, { ...read(p), consolePort: s.port });
    }
    try {
      const child = await service(s, 'console', args(s, '--console-serve'));
      await until(async () => {
        check(child.exitCode === null && !child.signalCode, 'Console exited during startup');
        try { return await consoleHealth(s); } catch (e) {
          if (!['ECONNREFUSED', 'ECONNRESET'].includes(e.code)) throw e;
        }
      }, 'Console startup timeout');
      return;
    } catch (e) {
      if (s.processes.console) await stop(s.processes.console);
      if (s.pendingLaunch || e.ambiguous || i === 2) throw e;
    }
  }
}
export async function launch(opts, peer = false, mode = 'chatonly') {
  if (!opts.cli) blocked('Supply a built her-cli with --cli');
  const runDir = safe(opts['run-dir']);
  const group = 420042;
  const owner = peer ? 8809 : 8808;
  const bot = peer ? 402 : 401;
  const s = { runDir, mode, runId: randomUUID(), group, owner, bot, nickname: 'Fixture' + bot,
    keys: ['group:' + group, 'private:' + owner], evidenceDir: safe(opts['evidence-dir'], true),
    statePath: safe(opts.state ?? path.join(runDir, 'state.json')), cli: tool(opts.cli),
    runtimeRoot: path.join(runDir, 'runtime'), installRoot: path.join(runDir, 'install'),
    commit: opts.commit ?? revision(), platform: process.platform, fixtureProfile: peer ? 'multi-instance' : 'fake-world',
    consoleKey: secret(), control: secret(), processes: {} };
  check(/^[a-f0-9]{7,64}$/i.test(s.commit), 'Invalid commit');
  s.consoleHash = hash(s.consoleKey);
  s.controlHash = hash(s.control);
  s.executableSha256 = digest(s.cli);
  validate(s);
  check(identity(process.pid), 'Process identity unavailable');
  for (const dir of [runDir, s.evidenceDir]) {
    check(!fs.existsSync(dir) || (fs.statSync(dir).isDirectory() && !fs.readdirSync(dir).length), 'Use fresh directories');
  }
  guard(s);
  for (const dir of [runDir, s.evidenceDir, s.installRoot, s.runtimeRoot, env(s).HOME, env(s).TEMP]) {
    fs.mkdirSync(dir, { recursive: true, mode: 0o700 });
  }
  const keys = { runId: s.runId, control: s.control, bot, nickname: s.nickname, owner, group,
    gateway: secret(), modelKey: secret() };
  write(input(s), keys);
  save(s);
  try {
    const child = await service(s, 'world', [safe(server)]);
    const ready = path.join(s.runDir, 'world-ready.json');
    await until(() => {
      check(child.exitCode === null && !child.signalCode, 'World exited before readiness');
      return fs.existsSync(ready);
    }, 'World readiness timeout');
    const info = read(ready);
    s.ports = info.ports;
    check(info.pid === child.pid && info.runId === s.runId && ['front', 'ws', 'chat'].every(k => validPort(s.ports[k])) &&
      new Set(Object.values(s.ports)).size === 3, 'World listener mismatch');
    await world(s);
    s.port = await reserve();
    seed(s, keys);
    await consoleStart(s);
    const applied = await request(s.port, '/api/settings/set', { 'x-console-token': s.consoleKey },
      JSON.stringify({ setting: 'harness.apiKey', value: keys.modelKey }));
    check(applied.isSet === true && !JSON.stringify(applied).includes(keys.modelKey), 'Model credential setup or redaction failed');
    const live = await service(s, 'live', [...args(s, '--live'), '--live-groups', s.keys.join(','), '--no-reconnect']);
    await until(() => {
      check(live.exitCode === null && !live.signalCode, 'Live bridge exited during startup');
      return gateway(s);
    }, 'Gateway readiness timeout');
    await doctor(s);
    return s;
  } catch (e) {
    for (const role of roles) if (s.processes[role]) await stop(s.processes[role]);
    if (e.ambiguous) s.unverifiedProcess = reason(e);
    save(s);
    evidence(s, 'launch-error.json', { runId: s.runId, reason: reason(e) });
    throw e;
  }
}

export async function cleanup(s) {
  owned(s);
  const report = { runId: s.runId, ok: false, processes: s.processes };
  try {
    check(!s.pendingLaunch, 'Pending launch, teardown refused');
    check(!s.unverifiedProcess, 'Unverified process, teardown refused');
    files(s.runDir, s.runId);
    const proofs = files(s.evidenceDir).filter(p => path.basename(p) === 'proof.json').map(p => [p, digest(p)]);
    for (const role of roles) {
      const proc = s.processes[role];
      if (proc && identity(proc.pid)) alive(proc);
    }
    for (const role of roles) if (s.processes[role]) await stop(s.processes[role]);
    const ports = [...Object.values(s.ports ?? {}), ...(s.port ? [s.port] : [])];
    for (const port of ports) {
      check(validPort(port), 'Invalid recorded port');
      await reserve(port);
    }
    report.released = ports;
    owned(s);
    files(s.runDir, s.runId);
    fs.rmSync(s.runDir, { recursive: true, maxRetries: 5, retryDelay: 200 });
    check(!fs.existsSync(s.runDir), 'Run directory still present');
    for (const [p, before] of proofs) check(digest(plain(p)) === before, 'Proof lost or changed');
    check(read(path.join(s.evidenceDir, 'manifest.json')).runId === s.runId, 'Evidence lost');
    report.proofsPreserved = proofs.length;
    report.ok = true;
    return report;
  } catch (e) {
    report.error = reason(e);
    throw e;
  } finally { evidence(s, 'cleanup.json', report); }
}
