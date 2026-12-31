import fs from 'node:fs';
import path from 'node:path';
import net from 'node:net';
import http from 'node:http';
import { spawn, spawnSync } from 'node:child_process';
import { randomBytes, randomUUID, createHash } from 'node:crypto';
import { once } from 'node:events';
import { setTimeout as delay } from 'node:timers/promises';
import { isDeepStrictEqual } from 'node:util';

const windows = process.platform === 'win32';
const host = '127.0.0.1';
const dependencies = { model: 'http://' + host + ':1', onebot: 'http://' + host + ':1', onebot_ws: 'ws://' + host + ':1' };
const marker = '.verify-her-owned.json';
const markers = [marker, '.verify-her-offline-owned.json'];
export const [primary, target] = [4201, 4202].map(id => 'group:' + id);
const osKeys = new Set('SYSTEMROOT WINDIR COMSPEC PATHEXT TEMP TMP TMPDIR HOME USERPROFILE LOCALAPPDATA APPDATA LANG LC_ALL TERM'.split(' '));
// Excludes inherited HER_* selectors, proxies, provider keys and transport credentials by construction.
const baseEnv = Object.fromEntries(Object.entries(process.env)
  .filter(([key]) => osKeys.has(key.toUpperCase())).map(([key, value]) => [key.toUpperCase(), value]));
export const secret = () => randomBytes(32).toString('hex');
export const hash = bytes => createHash('sha256').update(bytes).digest('hex');
const digest = file => hash(fs.readFileSync(file));
export const file = (s, name) => path.join(s.runtimeRoot, name);
export function read(p) {
  const raw = fs.readFileSync(plain(p), 'utf8');
  try { return JSON.parse(raw); } catch { throw Error('Invalid fixture JSON in ' + path.basename(p)); }
}
export function check(condition, message) {
  if (!condition) throw Error(message);
}
export function blocked(message) {
  throw Object.assign(Error(message), { blocked: true });
}

export function env(s) {
  const home = path.join(s.runDir, 'home');
  const tmp = path.join(s.runDir, 'tmp');
  return { ...baseEnv, HOME: home, USERPROFILE: home, APPDATA: home, LOCALAPPDATA: home,
    TEMP: tmp, TMP: tmp, TMPDIR: tmp, HER_TEST_BLOCK_PUBLIC_HOSTS: '1',
    HER_INSTALL_ROOT: s.installRoot, HER_VERIFY_RUN_ID: s.runId };
}

const key = p => windows ? path.resolve(p).toLowerCase() : path.resolve(p);
function overlaps(a, b) {
  const inside = (p, root) => {
    const rel = path.relative(key(root), key(p));
    return rel !== '..' && !rel.startsWith('..' + path.sep) && !path.isAbsolute(rel);
  };
  return inside(a, b) || inside(b, a);
}

function real(p) {
  try {
    return fs.realpathSync.native(p);
  } catch (e) {
    if (e.code !== 'ENOENT' || path.dirname(p) === p) throw e;
    return path.join(real(path.dirname(p)), path.basename(p));
  }
}

// Refuse redirected components, even dangling links and junctions in otherwise fresh paths.
export function plain(p, executable = false) {
  const full = path.resolve(p);
  if (windows) check(/^[a-z]:\\/i.test(full) && !/[:]|[. ](?:\\|$)/.test(full.slice(2)), 'Unsafe Windows path');
  for (let part = full; part !== path.dirname(part); part = path.dirname(part)) {
    const st = fs.lstatSync(part, { throwIfNoEntry: false });
    check(!st || (st.isDirectory() || (st.isFile() && (executable || st.nlink === 1) && part === full)), 'Refusing link or special path');
  }
  check(key(full) === key(real(full)), 'Refusing redirected path');
  return full;
}

const protectedNames = ['qqbot', 'qqbot-rust', 'qqbot-archive', 'qqbot-quarantine', 'her-orch/relay', 'her-vault'];
const protectedRoots = windows
  ? protectedNames.map(name => 'C:/' + name)
  : [...protectedNames.map(name => '/' + name), '/opt/qqbot', '/root/her-vault'];
const selectors = ['HER_INSTALL_ROOT', 'HER_RUNTIME_ROOT', 'HER_DATA_DIR', 'HER_HOME', 'HER_STATE_DIR', 'HER_CONFIG'];

function unprotected(p, resolved = real(path.resolve(p))) {
  const full = path.resolve(p);
  check(full !== path.parse(full).root, 'Refusing filesystem root');
  const paths = new Set([full, resolved]);
  for (const candidate of paths) {
    check(!/(?:^|\/)(?:qqbot(?:-rust|-archive|-quarantine)?|her-vault|her-orch\/relay)(?:\/|$)/.test(
      key(candidate).replaceAll('\\', '/')), 'Protected path component');
  }
  for (const root of [...protectedRoots, ...selectors.map(name => process.env[name])]) {
    if (!root?.trim()) continue;
    check(!/^[\\/]{2}/.test(root), 'Nonlocal protected root or selector');
    const absolute = path.resolve(root);
    for (const candidate of paths) check(!overlaps(candidate, absolute), 'Protected path overlap');
    try {
      const physicalRoot = real(absolute);
      for (const candidate of paths) check(!overlaps(candidate, physicalRoot), 'Protected path alias');
    } catch (error) {
      // An unprivileged Linux builder cannot traverse the root user's home.
      if (error.code !== 'EACCES' || root !== '/root/her-vault') throw error;
    }
  }
  return full;
}

function safe(p, executable = false) {
  const full = plain(p, executable);
  return unprotected(full);
}

function tool(candidate) {
  const resolved = fs.realpathSync.native(candidate);
  unprotected(candidate, resolved);
  check(!resolved.includes(path.delimiter) && !/^[\\/]{2}/.test(resolved) && fs.statSync(resolved).isFile(), 'Invalid tool path');
  fs.accessSync(resolved, fs.constants.X_OK);
  return resolved;
}

function discover(name) {
  for (const entry of (process.env.PATH ?? '').split(path.delimiter)) {
    const dir = entry.replace(/^"|"$/g, '');
    if (!path.isAbsolute(dir) || /^[\\/]{2}/.test(dir) || /[\\/]WindowsApps(?:[\\/]|$)/i.test(dir)) continue;
    try {
      return tool(path.join(dir, windows ? name + '.exe' : name));
    } catch { /* Skip missing, inaccessible or protected tools. */ }
  }
}

const git = discover('git');
export const pythons = [...new Set([discover('python3'), discover('python')].filter(Boolean))];
const powershell = windows && tool(path.join(baseEnv.SYSTEMROOT, 'System32/WindowsPowerShell/v1.0/powershell.exe'));
baseEnv.PATH = [...new Set([git, ...pythons, powershell].filter(Boolean).map(p => path.dirname(p)))].join(path.delimiter);

function checkEvidence(dir) {
  for (const start of new Set([path.resolve(dir), real(path.resolve(dir))])) {
    for (let parent = start; ; parent = path.dirname(parent)) {
      for (const name of markers) {
        check(!fs.lstatSync(path.join(parent, name), { throwIfNoEntry: false }), 'Evidence inside an owned run');
      }
      if (parent === path.dirname(parent)) break;
    }
  }
}

function validate(s) {
  const run = safe(s.runDir);
  const evidence = safe(s.evidenceDir);
  checkEvidence(evidence);
  check(safe(s.executablePath, true) === s.executablePath, 'Invalid CLI executable path');
  check(!overlaps(run, evidence) && !overlaps(run, s.executablePath) && !overlaps(evidence, s.executablePath),
    'Run, evidence and executable paths must be disjoint');
  check(s.runDir === run && s.evidenceDir === evidence &&
    s.installRoot === path.join(run, 'install') && s.runtimeRoot === path.join(run, 'runtime') &&
    path.dirname(safe(s.statePath)) === run && /^[a-z0-9_-]+\.json$/i.test(path.basename(s.statePath)),
  'Use a dedicated JSON state file directly inside the run directory');
  for (const name of ['install', 'runtime', 'home', 'tmp']) plain(path.join(run, name));
}

function write(p, value) {
  plain(p);
  const tmp = p + '.' + randomUUID();
  fs.writeFileSync(tmp, JSON.stringify(value, null, 2) + '\n', { flag: 'wx', mode: 0o600 });
  fs.renameSync(tmp, p);
}
export function evidence(s, name, value) {
  const dest = plain(path.join(s.evidenceDir, name));
  check(dest.startsWith(s.evidenceDir + path.sep), 'Invalid evidence destination');
  fs.mkdirSync(path.dirname(dest), { recursive: true });
  write(dest, value);
}
function record(s, entry) {
  if (!s.actions) return;
  fs.appendFileSync(plain(s.actions), JSON.stringify({ at: new Date().toISOString(), pid: s.pid, ...entry }) + '\n');
}
export function actions(s, feature) {
  s.actions = plain(path.join(s.evidenceDir, feature, 'actions.jsonl'));
  fs.mkdirSync(path.dirname(s.actions), { recursive: true });
  fs.writeFileSync(s.actions, '');
}

function commitId() {
  check(git, 'No validated git executable. Supply --commit');
  return spawnSync(git, ['rev-parse', 'HEAD'], { windowsHide: true, env: baseEnv, encoding: 'utf8' }).stdout?.trim();
}
export function cli(s, args, restore = false) {
  return runCli(s, args, env(s), restore);
}
function runCli(s, args, childEnv, restore = false) {
  check(digest(safe(s.executablePath, true)) === s.executableSha256, 'Candidate changed');
  if (restore) {
    // Only the parity-clock CLI gets these fixed process-control settings. No inherited test knobs.
    childEnv.HER_TEST_RESTORE_CONTROL = 'stdio';
    childEnv.HER_TEST_RESTORE_HEALTH = 'pass';
  }
  const result = spawnSync(s.executablePath, args, {
    env: childEnv, windowsHide: true, encoding: 'utf8', maxBuffer: 8 << 20,
    cwd: fs.existsSync(s.runDir) ? s.runDir : undefined,
    input: restore ? 'continue\ncontinue\n' : '',
  });
  record(s, { cli: restore ? ['backup', 'restore', '<archive>', '--confirm', '<redacted>'] : args, exit: result.status });
  check(!result.error && result.status === 0, 'CLI failed: ' + args.slice(0, 2).join(' ') + ' exit ' + result.status);
  return result.stdout.trim();
}

// Linux field 22 is relative to boot. The boot ID prevents reuse across a reboot.
function identity(pid) {
  check(Number.isSafeInteger(pid) && pid > 1, 'Invalid PID');
  if (windows) {
    const command = "$ErrorActionPreference='Stop'; $p=Get-CimInstance Win32_Process -Filter 'ProcessId=" + pid +
      "'; if ($p) { $p.CreationDate.ToUniversalTime().Ticks.ToString() }";
    const r = spawnSync(powershell, ['-NoProfile', '-NonInteractive', '-Command', command],
      { windowsHide: true, env: baseEnv, encoding: 'utf8', timeout: 15000 });
    check(!r.error && r.status === 0 && /^\d*$/.test(r.stdout.trim()), 'Cannot inspect process creation time');
    return r.stdout.trim() || null;
  }
  check(process.platform === 'linux', 'Process ownership requires Linux or Windows');
  try {
    const stat = fs.readFileSync('/proc/' + pid + '/stat', 'utf8');
    const fields = stat.slice(stat.lastIndexOf(')') + 2).split(' ');
    if (fields[0] === 'Z') return null;
    check(/^\d+$/.test(fields[19]), 'Invalid process creation stamp');
    return fs.readFileSync('/proc/sys/kernel/random/boot_id', 'utf8').trim() + ':' + fields[19];
  } catch (e) {
    if (e.code === 'ENOENT') return null;
    throw e;
  }
}

async function reserve(port = 0) {
  const server = net.createServer(socket => socket.destroy());
  server.listen(port, host);
  await once(server, 'listening');
  const selected = server.address().port;
  await new Promise((resolve, reject) => server.close(e => e ? reject(e) : resolve()));
  return selected;
}

export async function request(s, route, body, options = {}) {
  const method = options.method ?? (body === undefined ? 'GET' : 'POST');
  check(['GET', 'POST', 'PATCH', 'DELETE'].includes(method) && route.startsWith('/api/'), 'Invalid API request');
  const data = typeof body === 'string' ? body : JSON.stringify(body);
  const token = options.token === undefined ? s.consoleToken : options.token;
  const headers = {};
  if (options.agent) headers['x-agent-token'] = options.agent;
  if (token) headers['x-console-token'] = token;
  if (options.browser || options.cookie) {
    headers.host = 'her.localhost:' + s.port;
    headers.origin = 'http://' + headers.host;
    headers['sec-fetch-site'] = 'same-origin';
    if (options.cookie) headers.cookie = options.cookie;
  }
  if (data !== undefined) {
    headers['content-type'] = 'application/json';
    headers['content-length'] = Buffer.byteLength(data);
  }
  const response = await new Promise((resolve, reject) => {
    const req = http.request({ hostname: host, port: s.port, path: route, method, headers, agent: false,
      signal: AbortSignal.timeout(20000) }, res => {
      let raw = '';
      res.setEncoding('utf8');
      res.on('error', reject);
      res.on('data', chunk => { raw += chunk; });
      res.on('end', () => {
        try {
          resolve({ status: res.statusCode, value: JSON.parse(raw), cookie: res.headers['set-cookie']?.[0] });
        } catch { reject(Error(method + ' ' + route + ' returned invalid JSON')); }
      });
    });
    req.on('error', reject);
    req.end(data);
  });
  const expected = options.status ?? 200;
  record(s, { method, route, expected, status: response.status });
  check(response.status === expected && response.value && typeof response.value === 'object' &&
    !Array.isArray(response.value), method + ' ' + route + ' expected ' + expected + ', received ' + response.status);
  if (expected >= 400) check(response.value.ok === false, 'Missing refusal result on ' + route);
  else check(response.value.ok !== false, 'Unsuccessful result on ' + route);
  return response;
}
export async function api(...args) {
  return (await request(...args)).value;
}
export async function settings(s) {
  const view = await api(s, '/api/settings');
  check(view.ok && !view.storeError && Array.isArray(view.settings) && view.settings.length &&
    view.settings.every(row => row.key && row.kind?.type), 'Invalid checked settings');
  const rows = new Map(view.settings.map(row => [row.key, row]));
  check(rows.size === view.settings.length && Number(rows.get('ownerQQ')?.value) === s.ownerQQ,
    'Unexpected registry or effective owner');
  return rows;
}

function manifest(s) {
  const { consoleToken, actions, ...info } = s;
  return info;
}
function save(s) {
  write(s.statePath, { ...manifest(s), consoleToken: s.consoleToken });
  write(path.join(s.runDir, marker), manifest(s));
  evidence(s, 'manifest.json', manifest(s));
}

function owned(s) {
  validate(s);
  const proof = read(path.join(s.runDir, marker));
  check(s.runId && isDeepStrictEqual(proof, manifest(s)) &&
    isDeepStrictEqual(proof, read(plain(path.join(s.evidenceDir, 'manifest.json')))), 'Run ownership mismatch');
  check(hash(s.consoleToken) === s.consoleTokenHash, 'State credential mismatch');
}

export function loadState(state) {
  const statePath = safe(state);
  const s = read(statePath);
  check(statePath === s.statePath && !Object.hasOwn(s, 'actions'), 'Invalid state file');
  validate(s);
  const launchRecord = read(path.join(s.evidenceDir, 'manifest.json'));
  check(launchRecord.runDir === s.runDir && launchRecord.statePath === statePath &&
    launchRecord.evidenceDir === s.evidenceDir, 'State points outside the recorded run');
  return s;
}
async function health(s) {
  const h = await api(s, '/api/health', undefined, { token: null });
  check(h.ok === true && h.pid === s.pid && h.port === s.port, 'Listener identity mismatch');
}

export async function doctor(s) {
  const report = { runId: s.runId, pid: s.pid, port: s.port, ok: false };
  try {
    owned(s);
    report.owned = true;
    check(digest(safe(s.executablePath, true)) === s.executableSha256, 'Executable hash mismatch');
    report.executableSha256 = s.executableSha256;
    check(s.creationTime && identity(s.pid) === s.creationTime, 'Process identity mismatch');
    report.creationTime = s.creationTime;
    check(isDeepStrictEqual(read(plain(file(s, 'dependencies.json'))), dependencies), 'Unexpected dependencies');
    const desired = read(plain(file(s, 'data/lifecycle/desired-state.json')));
    const config = read(file(s, 'config/config.json'));
    check(config.verifyRunId === s.runId && config.consolePort === s.port &&
      desired.state === 'running', 'Unexpected fixture, port or desired state');
    await health(s);
    report.health = true;
    const status = await api(s, '/api/status');
    check(status.ownerQQ === s.ownerQQ, 'Status owner mismatch');
    report.mode = status.mode;
    check(['chatonly', 'mimic', 'closed-agent'].includes(report.mode), 'Invalid status mode');
    const registry = await settings(s);
    report.settings = registry.size;
    report.ownerQQ = Number((await api(s, '/api/whitelist')).ownerQQ);
    check(report.ownerQQ === s.ownerQQ && fs.statSync(plain(file(s, 'data/settings.db'))).size > 0 &&
      config.settingsStoreRequired, 'Unexpected owner or missing settings migration');
    report.ok = true;
    return report;
  } catch (error) {
    report.error = error.message;
    throw error;
  } finally {
    evidence(s, 'doctor.json', report);
  }
}

function seed(s, profile) {
  for (const dir of ['config', 'data/lifecycle', 'data/logs', 'resources/audio', 'user/dsh', 'backups']) {
    fs.mkdirSync(file(s, dir), { recursive: true });
  }
  write(file(s, 'dependencies.json'), dependencies);
  write(file(s, 'config/config.json'), {
    verifyRunId: s.runId, ownerQQ: s.ownerQQ, consoleToken: s.consoleToken, consolePort: s.port,
    allow: { private: [s.ownerQQ], groups: [4201] },
    rollout: { enabled: true, rustGroups: [primary] },
    socialV2: { reply: { wakeQuietMs: 3000 }, sticker: { enabled: false }, voice: { enabled: false } },
    slang: { enabled: false }, backup: { dir: 'backups', includeState: true }, time: { zone: 'UTC' },
  });
  write(file(s, 'data/mode.json'), { mode: 'mimic', closedAgentPreset: '' });
  const conversation = () => ({ agentToken: secret(), unread: [], recentMessages: [], wakeTimes: [], sendTimes: [] });
  const conversations = { [primary]: conversation(), [target]: conversation() };
  write(file(s, 'data/social-v2.json'), { paused: false, conversations });
  write(file(s, 'data/lifecycle/desired-state.json'),
    { v: 1, state: 'running', by: 'verify-her', reason: s.runId, at: Date.now(), revision: 1 });
  if (profile === 'interrupted') {
    // Let the Rust writer import all rows atomically into the current conversations.db schema.
    const rows = ['bootstrap', 'abandon', 'retry'].flatMap((name, i) => {
      const turn = s.runId + '-' + name;
      const t = Date.now() - 1000 + i * 2;
      return [
        { k: 'begun', t, turn, key: primary, backend: 'harness', mode: 'mimic',
          reason: 'atMention', epoch: hash(conversations[primary].agentToken).slice(0, 16), inbound: [] },
        { k: 'unknown', t: t + 1, turn, reason: 'send-unresolved', detail: name },
      ];
    });
    fs.writeFileSync(file(s, 'data/turn-ledger.jsonl'), rows.map(r => JSON.stringify(r)).join('\n') + '\n');
  }
}

export async function stop(s, requireFreePort = true) {
  owned(s);
  return terminateRecorded(s, requireFreePort);
}

async function terminateRecorded(s, requireFreePort) {
  check(Number.isInteger(s.port) && s.port > 0 && s.port <= 65535 && s.creationTime, 'Incomplete ownership record');
  const current = identity(s.pid);
  if (current) {
    check(current === s.creationTime, 'PID reused, refusing termination');
    process.kill(s.pid, 'SIGTERM');
    for (let i = 0; i < 30; ++i) {
      await delay(150);
      if (!identity(s.pid)) break;
    }
  }
  check(!identity(s.pid), 'PID still present');
  if (requireFreePort) await reserve(s.port);
  return Boolean(current);
}

export async function start(s) {
  for (let attempt = 0; attempt < 3; ++attempt) {
    if (attempt) {
      s.port = await reserve();
      const config = file(s, 'config/config.json');
      write(config, { ...read(config), consolePort: s.port });
    }
    check(digest(safe(s.executablePath, true)) === s.executableSha256, 'Executable hash mismatch');
    const child = spawn(s.executablePath, ['--runtime-root', s.runtimeRoot, '--console-serve', '--console-port', String(s.port)],
      { env: env(s), cwd: s.runDir, detached: true, windowsHide: true, stdio: 'ignore' });
    await once(child, 'spawn');
    child.unref();
    s.pid = child.pid;
    s.creationTime = null;
    for (let n = 0; n < 3 && !s.creationTime; n++) {
      if (n) await delay(150);
      if (child.exitCode !== null || child.signalCode) break;
      try {
        s.creationTime = identity(child.pid);
      } catch (e) {
        if (n === 2) throw Error('Unable to establish ownership of PID ' + child.pid + ': ' + e.message);
      }
    }
    if (!s.creationTime) {
      check(child.exitCode !== null || child.signalCode, 'Missing process identity, refusing to signal PID ' + child.pid);
      continue;
    }
    try {
      save(s);
    } catch (error) {
      // Direct child, with PID and creation time already recorded in memory.
      await terminateRecorded(s, false);
      throw error;
    }
    let ready = false;
    try {
      for (let i = 0; i < 100; ++i) {
        if (child.exitCode !== null || child.signalCode) break;
        try {
          await health(s);
          ready = true;
          break;
        } catch (e) {
          if (e.code !== 'ECONNREFUSED' && e.code !== 'ECONNRESET') throw e;
        }
        await delay(120);
      }
      if (ready) return await doctor(s);
    } catch (error) {
      await stop(s, false);
      if (ready || attempt === 2) throw error;
      continue;
    }
    await stop(s, false);
  }
  throw Error('Console startup failed after three port reservations');
}

function fresh(dir) {
  check(!fs.existsSync(dir) || (fs.statSync(dir).isDirectory() && fs.readdirSync(dir).length === 0),
    'Use fresh empty run and evidence directories');
}

export async function launch(opts, profile = 'configured') {
  const runDir = safe(opts['run-dir']);
  const consoleToken = secret();
  const s = {
    runId: randomUUID(), runDir, runtimeRoot: path.join(runDir, 'runtime'), installRoot: path.join(runDir, 'install'),
    evidenceDir: safe(opts['evidence-dir']), statePath: safe(opts.state ?? path.join(runDir, 'state.json')),
    executablePath: safe(opts.cli, true), commit: opts.commit ?? commitId(), platform: process.platform,
    fixtureProfile: profile, ownerQQ: profile === 'configured' ? 8808 : 8809,
    consoleToken, consoleTokenHash: hash(consoleToken),
  };
  check(/^[a-f0-9]{7,64}$/i.test(s.commit ?? ''), 'Supply --commit with a source revision');
  validate(s);
  check(identity(process.pid), 'Cannot read process creation stamps');
  fresh(runDir);
  fresh(s.evidenceDir);
  check(fs.statSync(s.executablePath).isFile(), 'Invalid CLI executable');
  s.executableSha256 = digest(s.executablePath);
  const guardEnv = env(s);
  delete guardEnv.HER_INSTALL_ROOT;
  for (const dir of [runDir, s.evidenceDir]) {
    const args = ['install-root', 'check-development', '--runtime-root', dir];
    check(JSON.parse(runCli(s, args, guardEnv)).ok, 'Default development root refused');
    if (process.env.HER_INSTALL_ROOT !== undefined) {
      const hostEnv = { ...guardEnv, HER_INSTALL_ROOT: process.env.HER_INSTALL_ROOT };
      check(JSON.parse(runCli(s, args, hostEnv)).ok, 'Host development root refused');
    }
  }
  for (const dir of [runDir, s.evidenceDir, s.installRoot, path.join(runDir, 'home'), path.join(runDir, 'tmp')]) {
    fs.mkdirSync(dir, { recursive: true, mode: 0o700 });
  }
  s.port = await reserve();
  seed(s, profile);
  try {
    await start(s);
    return s;
  } catch (error) {
    // A failed port attempt may have left a valid, stopped ownership record.
    if (fs.existsSync(s.statePath)) {
      const last = loadState(s.statePath);
      if (last.runId === s.runId && !identity(last.pid)) await cleanup(last);
    }
    throw error;
  }
}

function files(dir) {
  return fs.readdirSync(dir).flatMap(name => {
    const p = plain(path.join(dir, name));
    return fs.statSync(p).isDirectory() ? files(p) : [p];
  });
}

function checkTeardown(s) {
  const expectedMarker = key(path.join(s.runDir, marker));
  for (const p of files(s.runDir)) {
    const name = windows ? path.basename(p).toLowerCase() : path.basename(p);
    check(name !== 'proof.json', 'Run contains retained evidence');
    if (markers.includes(name)) check(key(p) === expectedMarker && read(p).runId === s.runId, 'Run contains a foreign ownership marker');
  }
}

const peerPath = s => path.join(s.runDir, 'peer', 'state.json');
export async function cleanup(s) {
  owned(s);
  const report = { runId: s.runId, pid: s.pid, creationTime: s.creationTime, port: s.port, ok: false };
  try {
    checkTeardown(s);
    const retained = files(s.evidenceDir);
    report.terminated = await stop(s);
    owned(s);
    checkTeardown(s);
    fs.rmSync(s.runDir, { recursive: true, maxRetries: 5, retryDelay: 200 });
    report.runDirRemoved = !fs.existsSync(s.runDir);
    report.pidGone = !identity(s.pid);
    await reserve(s.port);
    report.portFree = true;
    report.evidenceFiles = retained.length;
    report.evidencePreserved = retained.every(p => fs.statSync(plain(p)).isFile());
    check(report.runDirRemoved && report.pidGone && report.evidencePreserved, 'Incomplete cleanup');
    report.ok = true;
    return report;
  } catch (error) {
    report.error = error.message;
    throw error;
  } finally {
    evidence(s, 'cleanup.json', report);
  }
}

export async function withPeer(s, proof, work) {
  const peer = await launch({
    cli: s.executablePath, commit: s.commit, 'run-dir': path.dirname(peerPath(s)),
    'evidence-dir': path.join(s.evidenceDir, proof.feature, randomUUID()),
  }, proof.fixtureProfile);
  try {
    peer.actions = s.actions;
    check(peer.pid !== s.pid && peer.port !== s.port && peer.runtimeRoot !== s.runtimeRoot &&
      peer.consoleTokenHash !== s.consoleTokenHash && peer.ownerQQ !== s.ownerQQ, 'Peer isolation failed');
    proof.observed.peer = { runId: peer.runId, pid: peer.pid, port: peer.port, ownerQQ: peer.ownerQQ };
    return await work(peer);
  } finally {
    proof.independentSideEffects.peerCleanup = await cleanup(peer);
  }
}
