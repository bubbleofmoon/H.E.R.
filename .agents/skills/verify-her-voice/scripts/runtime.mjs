import fs from 'node:fs';
import path from 'node:path';
import net from 'node:net';
import { fileURLToPath } from 'node:url';
import { spawn, spawnSync } from 'node:child_process';
import { once } from 'node:events';
import { randomUUID, createHash } from 'node:crypto';
import { setTimeout as delay } from 'node:timers/promises';
import { isDeepStrictEqual } from 'node:util';

export const windows = process.platform === 'win32';
export const host = '127.0.0.1';
export const repo = fileURLToPath(new URL('../../../../', import.meta.url));
const marker = '.verify-her-voice-owned.json';
const markers = [marker, '.verify-her-owned.json', '.verify-her-offline-owned.json', '.verify-her-bridge-owned.json'];
const names = ['qqbot', 'qqbot-rust', 'qqbot-archive', 'qqbot-quarantine', 'her-vault', 'her-orch/relay'];
const protectedRoots = windows ? names.map(n => 'C:/' + n) : [...names.map(n => '/' + n), '/opt/qqbot', '/root/her-vault'];
const selectors = ['HER_INSTALL_ROOT', 'HER_RUNTIME_ROOT', 'HER_DATA_DIR', 'HER_HOME', 'HER_STATE_DIR', 'HER_CONFIG'];
const hash = data => createHash('sha256').update(data).digest('hex');
export { hash };
export class Failure extends Error {}
export class Blocked extends Failure {}
export function check(ok, message) {
  if (!ok) throw new Failure(message);
}
export function reason(error) {
  return error instanceof Failure ? error.message : 'Operation failed (' + (error.code || error.name) + ')';
}
const stat = p => fs.lstatSync(p, { throwIfNoEntry: false });
const key = p => windows ? path.resolve(p).toLowerCase() : path.resolve(p);
function overlaps(a, b) {
  const inside = (p, root) => {
    const rel = path.relative(key(root), key(p));
    return !path.isAbsolute(rel) && rel !== '..' && !rel.startsWith('..' + path.sep);
  };
  return inside(a, b) || inside(b, a);
}
function local(p) {
  check(typeof p === 'string' && p.trim() && !/^[\\/]{2}/.test(p) && !/[\0\r\n]/.test(p), 'Unsafe or UNC path');
  const full = path.resolve(p);
  check(!/^[\\/]{2}/.test(full), 'Refusing UNC resolution');
  if (windows) {
    check(/^[a-z]:\\/i.test(full) && !/[:*?"<>|]|[. ](?:\\|$)/.test(full.slice(2)) &&
      !/\\(?:con|nul|aux|prn|com\d|lpt\d)(?:[.\\]|$)/i.test(full), 'Unsafe Windows path');
  }
  return full;
}
function physical(p) {
  try { return local(fs.realpathSync.native(p)); }
  catch (e) {
    if (e.code !== 'ENOENT' || path.dirname(p) === p) throw e;
    return path.join(physical(path.dirname(p)), path.basename(p));
  }
}
function protections() {
  const roots = new Set();
  for (const p of [...protectedRoots, ...selectors.map(name => process.env[name])]) {
    if (!p?.trim()) continue;
    check(windows || !/^[a-z]:/i.test(p), 'Foreign drive selector on Linux');
    check(!/(?:^|[\\/])\.\.(?:[\\/]|$)/.test(p), 'Parent traversal in protected root or selector');
    const full = local(p);
    roots.add(full);
    try { roots.add(physical(full)); }
    catch (e) {
      if (e.code !== 'EACCES' || p !== '/root/her-vault') throw e;
    }
  }
  return roots;
}
let roots;
function unprotected(p) {
  roots ??= protections();
  check(path.dirname(p) !== p && !/(?:^|\/)(?:qqbot(?:-rust|-archive|-quarantine)?|her-vault|her-orch\/relay)(?:\/|$)/i
    .test(p.replaceAll('\\', '/')), 'Protected path');
  for (const root of roots) check(!overlaps(p, root), 'Protected root or selector overlap');
}
export function safe(p) {
  const full = local(p);
  unprotected(full);
  const parts = [];
  for (let q = full; path.dirname(q) !== q; q = path.dirname(q)) parts.push(q);
  for (const q of parts.reverse()) {
    const st = stat(q);
    check(!st || st.isDirectory() || (q === full && st.isFile() && st.nlink === 1), 'Link or special path refused');
  }
  const actual = physical(full);
  unprotected(actual);
  check(key(actual) === key(full), 'Redirected path refused');
  return full;
}
function tool(p) {
  const full = local(p);
  unprotected(full);
  const resolved = local(fs.realpathSync.native(full));
  unprotected(resolved);
  check(!resolved.includes(path.delimiter) && fs.statSync(resolved).isFile() &&
    (!windows || /\.exe$/i.test(resolved)), 'Invalid executable');
  fs.accessSync(resolved, fs.constants.X_OK);
  return resolved;
}
function discoverGit() {
  for (const entry of (process.env.PATH || '').split(path.delimiter)) {
    const dir = entry.replace(/^"|"$/g, '');
    if (!path.isAbsolute(dir) || /^[\\/]{2}/.test(dir) || /[\\/]WindowsApps(?:[\\/]|$)/i.test(dir)) continue;
    try { return tool(path.join(dir, windows ? 'git.exe' : 'git')); }
    catch { /* Skip missing, inaccessible or unsafe candidates. */ }
  }
  throw new Blocked('Supply --commit or a local Git executable');
}
function childOptions(s, exe) {
  const home = safe(path.join(s.runDir, 'home'));
  const temp = safe(path.join(s.runDir, 'tmp'));
  const env = {
    PATH: path.dirname(tool(exe)), HOME: home, USERPROFILE: home, LOCALAPPDATA: home, APPDATA: home,
    TMP: temp, TEMP: temp, TMPDIR: temp, HER_TEST_BLOCK_PUBLIC_HOSTS: '1',
    HER_INSTALL_ROOT: safe(path.join(s.runDir, 'install')),
  };
  if (windows) env.SystemRoot = env.WINDIR = safe(process.env.SystemRoot);
  return { cwd: s.runDir, env, windowsHide: true };
}
export function powershell(s, script, extra = {}) {
  const exe = tool(path.join(local(process.env.SystemRoot), 'System32/WindowsPowerShell/v1.0/powershell.exe'));
  const options = childOptions(s, exe);
  Object.assign(options.env, extra);
  const command = "$ErrorActionPreference='Stop'; [Console]::OutputEncoding=[Text.UTF8Encoding]::new($false); " + script;
  const result = spawnSync(exe, ['-NoLogo', '-NoProfile', '-NonInteractive', '-Command', command],
    { ...options, timeout: 30000, encoding: 'utf8' });
  check(!result.error && result.status === 0, 'PowerShell check failed');
  return result.stdout.trim();
}
function revision(s) {
  const git = discoverGit();
  const r = spawnSync(git, ['-C', safe(repo), 'rev-parse', 'HEAD'],
    { ...childOptions(s, git), timeout: 10000, encoding: 'utf8' });
  if (r.status !== 0) throw new Blocked('Cannot read checkout revision, supply --commit');
  return r.stdout.trim();
}
function ancestors(dir, refuseEvidence = false) {
  for (const start of new Set([dir, physical(dir)])) {
    for (let current = start; ; current = path.dirname(current)) {
      for (const name of markers) check(!stat(path.join(current, name)), 'Nested owned run refused');
      if (refuseEvidence) {
        const file = path.join(current, 'manifest.json');
        if (stat(file)) {
          const data = fs.readFileSync(safe(file), 'utf8').trimStart();
          let record;
          try { record = JSON.parse(data); }
          catch (e) { if (!(e instanceof SyntaxError)) throw e; }
          check(typeof record?.runId !== 'string', 'Run inside verification evidence refused');
        }
      }
      if (current === path.dirname(current)) break;
    }
  }
}
function layout(s) {
  const { runDir, evidenceDir, statePath } = s;
  check(safe(runDir) === runDir && safe(evidenceDir) === evidenceDir && safe(statePath) === statePath &&
    path.dirname(statePath) === runDir && /^[a-z0-9_-]+\.json$/i.test(path.basename(statePath)) &&
    path.basename(statePath).toLowerCase() !== 'proof.json', 'Use a dedicated JSON state file directly under run-dir');
  check(!overlaps(runDir, evidenceDir), 'Overlapping run and evidence');
  ancestors(evidenceDir);
  ancestors(path.dirname(runDir), true);
  for (const dir of [runDir, evidenceDir]) {
    for (const input of [repo, s.bin, s.httpBin, s.modelDir].filter(Boolean)) {
      check(!overlaps(dir, input), 'Output overlaps checkout or input');
    }
  }
  for (const name of ['install', 'home', 'tmp', 'model']) safe(path.join(runDir, name));
}
export function write(p, value) {
  const dest = safe(p);
  const temp = safe(dest + '.' + randomUUID());
  const data = typeof value === 'string' ? value : JSON.stringify(value, null, 2) + '\n';
  fs.writeFileSync(temp, data, { flag: 'wx', mode: 0o600 });
  fs.renameSync(temp, dest);
}
const read = p => JSON.parse(fs.readFileSync(safe(p), 'utf8'));
function digest(p) {
  const fd = fs.openSync(p, 'r');
  try {
    const sha = createHash('sha256');
    const buffer = Buffer.allocUnsafe(1024 * 1024);
    let size;
    while ((size = fs.readSync(fd, buffer)) > 0) sha.update(buffer.subarray(0, size));
    return sha.digest('hex');
  } finally { fs.closeSync(fd); }
}
export function manifest(s) {
  const { runId, commit, platform, profile, binSha256, serverSha256, pid, creationTime, port,
    model, startup, status, detail } = s;
  return { runId, commit: commit ?? null, platform, profile, binSha256: binSha256 ?? null,
    serverSha256: serverSha256 ?? null, pid, creationTime, port, model: model ?? null,
    startup, status, detail, stateSha256: hash(JSON.stringify(s)) };
}
function save(s) {
  write(s.statePath, s);
  write(path.join(s.runDir, marker), manifest(s));
  write(path.join(s.evidenceDir, 'manifest.json'), manifest(s));
}
export function load(statePath) {
  const file = safe(statePath);
  const s = read(file);
  check(s.statePath === file && s.platform === process.platform && /^[\da-f-]{36}$/.test(s.runId), 'Invalid state identity');
  layout(s);
  const record = manifest(s);
  check(isDeepStrictEqual(read(path.join(s.runDir, marker)), record) &&
    isDeepStrictEqual(read(path.join(s.evidenceDir, 'manifest.json')), record), 'Ownership records disagree');
  return s;
}
function prepareModel(s) {
  if (!s.modelDir || !stat(s.modelDir)) return { missing: '--model-dir absent or missing' };
  check(stat(s.modelDir).isDirectory(), 'Expected model directory');
  const files = ['model.int8.onnx', 'tokens.txt'];
  for (const file of files) {
    const info = stat(safe(path.join(s.modelDir, file)));
    if (!info?.isFile() || !info.size) return { missing: 'missing or empty ' + file };
  }
  // Omit optional VAD so even synthetic silence reaches the recognizer.
  const model = { vad: false };
  for (const file of files) {
    const dest = safe(path.join(s.runDir, 'model', file));
    fs.copyFileSync(safe(path.join(s.modelDir, file)), dest, fs.constants.COPYFILE_EXCL);
    model[file] = digest(dest);
  }
  return model;
}
function candidate(s) {
  check(tool(s.bin) === s.bin && digest(s.bin) === s.binSha256, 'Candidate changed');
  const exe = s.profile === 'http-component' ? s.httpBin : s.bin;
  check(tool(exe) === exe && (exe === s.bin ? s.binSha256 : digest(exe)) === s.serverSha256, 'Server changed');
  return exe;
}

function inspect(s, listener = false, terminate = false) {
  const { pid, port, creationTime } = s;
  check(Number.isSafeInteger(pid) && pid > 1 && Number.isInteger(port) && port > 0 && port <= 65535, 'Invalid process record');
  const exe = s.profile === 'http-component' ? s.httpBin : s.bin;
  if (windows) {
    // When stopping, pin the process handle before rechecking CIM identity.
    const output = powershell(s, [
      "$p=Get-CimInstance Win32_Process -Filter 'ProcessId=" + pid + "'",
      'if(!$p){exit 0}',
      '$stamp=$p.CreationDate.ToUniversalTime().Ticks.ToString()',
      'if($p.ExecutablePath -ne $env:VOICE_EXE -or !$p.CommandLine.Contains($env:VOICE_BIND)){throw "wrong process"}',
      'if($env:VOICE_STAMP -and $stamp -ne $env:VOICE_STAMP){throw "PID reused"}',
      listener ? [
        "$rows=@(Get-CimInstance -Namespace root/StandardCimv2 -ClassName MSFT_NetTCPConnection -Filter 'State=2 AND LocalPort=" + port + "')",
        'if($rows.Count -ne 1 -or $rows[0].OwningProcess -ne ' + pid +
          ' -or $rows[0].LocalAddress -ne "' + host + '"){throw "wrong listener"}',
      ].join('; ') : '',
      terminate ? [
        '$proc=[Diagnostics.Process]::GetProcessById(' + pid + ')',
        '$null=$proc.Handle',
        "$again=Get-CimInstance Win32_Process -Filter 'ProcessId=" + pid + "'",
        'if(!$again -or $again.CreationDate.ToUniversalTime().Ticks.ToString() -ne $env:VOICE_STAMP){throw "PID reused"}',
        '$proc.Kill()', 'if(!$proc.WaitForExit(5000)){throw "still running"}',
      ].join('; ') : '',
      '$stamp',
    ].filter(Boolean).join('; '), { VOICE_EXE: exe, VOICE_STAMP: creationTime || '', VOICE_BIND: host + ':' + port });
    check(/^\d*$/.test(output), 'Invalid CIM creation stamp');
    return output || null;
  }
  const dir = '/proc/' + pid;
  let raw;
  try { raw = fs.readFileSync(dir + '/stat', 'utf8'); }
  catch (e) { if (e.code === 'ENOENT' || e.code === 'ESRCH') return null; throw e; }
  const fields = raw.slice(raw.lastIndexOf(')') + 2).split(' ');
  if (fields[0] === 'Z') return null;
  check(/^\d+$/.test(fields[19]), 'Missing Linux start time');
  const stamp = fs.readFileSync('/proc/sys/kernel/random/boot_id', 'utf8').trim() + ':' + fields[19];
  check(!creationTime || creationTime === stamp, 'PID reused');
  try {
    check(fs.realpathSync.native(dir + '/exe') === exe &&
      fs.readFileSync(dir + '/cmdline', 'utf8').split('\0').includes(host + ':' + port), 'Process image or arguments changed');
  } catch (e) { if (e.code === 'ENOENT' || e.code === 'ESRCH') return null; throw e; }
  if (listener) {
    const rows = fs.readFileSync('/proc/net/tcp', 'utf8').trim().split('\n').slice(1)
      .map(line => line.trim().split(/\s+/)).filter(row => row[3] === '0A' && parseInt(row[1].split(':')[1], 16) === port);
    check(rows.length === 1 && rows[0][1].startsWith('0100' + '007F:') &&
      fs.readdirSync(dir + '/fd').some(fd => {
        try { return fs.readlinkSync(dir + '/fd/' + fd) === 'socket:[' + rows[0][9] + ']'; }
        catch (e) { if (e.code !== 'ENOENT') throw e; return false; }
      }), 'Wrong listener owner');
  }
  if (terminate) {
    try { process.kill(pid, 'SIGTERM'); }
    catch (e) { if (e.code === 'ESRCH') return null; throw e; }
  }
  return stamp;
}

async function reserve(port = 0) {
  const server = net.createServer(socket => socket.destroy());
  server.listen({ port, host, exclusive: true });
  await once(server, 'listening');
  const selected = server.address().port;
  await new Promise((resolve, reject) => server.close(err => err ? reject(err) : resolve()));
  return selected;
}
async function stop(s) {
  if (!s.pid) return false;
  check(s.creationTime, 'No verified creation time, refusing termination');
  if (!inspect(s, false, true)) return false;
  for (let n = 0; n < 50; n++) {
    await delay(100);
    if (!inspect(s)) return true;
  }
  throw new Failure('Owned process still present');
}
export function verify(s, requireListener = true) {
  if (s.status === 'fail') throw new Failure(s.detail);
  if (s.status === 'blocked' && !s.binSha256) throw new Blocked(s.detail);
  candidate(s);
  if (!s.pid) {
    check(s.status === 'blocked', 'No recorded process');
    if (requireListener) throw new Blocked(s.detail);
    return;
  }
  check(s.creationTime && inspect(s, true) === s.creationTime, 'Owned listener missing');
  if (s.profile === 'sherpa') {
    for (const file of ['model.int8.onnx', 'tokens.txt']) {
      check(digest(safe(path.join(s.runDir, 'model', file))) === s.model[file], 'Model changed');
    }
  }
}
function startupReason(log) {
  const line = log.split(/\r?\n/).find(l => l.startsWith('[her-voice] ')) || '';
  if (line.includes('runtime engine not enabled')) return 'runtime engine not enabled (requires --features sherpa)';
  for (const why of ['model directory does not exist', 'missing model.int8.onnx in model directory',
    'missing tokens.txt in model directory', 'failed to initialize SenseVoice recognizer', 'failed to initialize Silero VAD']) {
    if (line === '[her-voice] model init failed: ' + why) return 'model init failed: ' + why;
  }
  if (line.startsWith('[her-voice] bind failed:')) return 'bind failed';
  return 'unexpected server exit';
}
async function start(s, health) {
  const component = s.profile === 'http-component';
  for (let attempt = 0; attempt < 3; attempt++) {
    s.port = await reserve();
    const address = host + ':' + s.port;
    const args = ['--listen', address];
    if (!component) args.push('--model-dir', path.join(s.runDir, 'model'));
    const exe = candidate(s);
    const log = safe(path.join(s.runDir, randomUUID() + '.log'));
    const fd = fs.openSync(log, 'wx', 0o600);
    let child;
    try {
      const options = childOptions(s, exe);
      s.pendingLaunch = { profile: s.profile, port: s.port, startedAt: new Date().toISOString() };
      save(s);
      child = spawn(exe, args, { ...options, detached: true, stdio: ['ignore', 'ignore', fd] });
    } catch (e) {
      delete s.pendingLaunch;
      save(s);
      throw e;
    } finally { fs.closeSync(fd); }
    try {
      await once(child, 'spawn');
    } catch (e) {
      delete s.pendingLaunch;
      save(s);
      throw e;
    }
    child.unref();
    s.pid = child.pid;
    s.creationTime = null;
    const deadline = Date.now() + 90000;
    const banner = component ? '[voice-fixture] listening on ' + address :
      '[her-voice] listening on ' + address + ' (threads=4, max_seconds=60, max_bytes=' + (4 * 1024 * 1024) + ', vad=false)';
    while (Date.now() < deadline && child.exitCode === null && !child.signalCode) {
      if (!s.creationTime) {
        try { s.creationTime = inspect(s); }
        catch (e) {
          // A rejected configuration can exit between stat and exe readback.
          await delay(100);
          if (child.exitCode !== null || child.signalCode) break;
          s.creationTime = inspect(s);
        }
        if (s.creationTime) {
          delete s.pendingLaunch;
          save(s);
        }
      }
      if (s.creationTime && fs.readFileSync(log, 'utf8').split(/\r?\n/).includes(banner)) {
        check(component || !s.model.missing, 'Unexpected listener without model');
        verify(s);
        await health(s);
        s.startup.push({ profile: s.profile, port: s.port, banner });
        return;
      }
      await delay(100);
    }
    check(child.exitCode !== null || child.signalCode, 'Server startup deadline exceeded');
    s.pid = s.creationTime = s.port = null;
    delete s.pendingLaunch;
    const why = startupReason(fs.readFileSync(log, 'utf8'));
    s.startup.push({ profile: s.profile, exit: child.exitCode, reason: why });
    save(s);
    if (child.exitCode === 2 && why === 'bind failed') continue;
    if (!component && child.exitCode === 2 && (why.startsWith('runtime engine') ||
      (s.model.missing && why.startsWith('model init failed: missing')))) {
      s.detail = [s.model.missing, why].filter(Boolean).join(' | ');
      if (s.httpBin) {
        s.profile = 'http-component';
        s.serverSha256 = digest(s.httpBin);
        return start(s, health);
      }
      throw new Blocked(s.detail + ' | no --http-bin for component checks');
    }
    throw new Failure(why + ' (exit ' + child.exitCode + ')');
  }
  throw new Failure('Three loopback bind failures');
}
function checkDevelopment(s, cli, hostRoot) {
  const { env, windowsHide } = childOptions(s, cli);
  delete env.HER_INSTALL_ROOT;
  const environments = [env];
  if (hostRoot !== undefined) environments.push({ ...env, HER_INSTALL_ROOT: hostRoot });
  for (const dir of [s.runDir, s.evidenceDir]) {
    const args = ['install-root', 'check-development', '--runtime-root', dir];
    for (const childEnv of environments) {
      const result = spawnSync(cli, args, { env: childEnv, windowsHide, timeout: 10000, encoding: 'utf8' });
      check(!result.error && result.status === 0 && JSON.parse(result.stdout)?.ok === true, 'Development root refused');
    }
  }
}
export async function launch(opts, health) {
  const hostRoot = process.env.HER_INSTALL_ROOT;
  if (hostRoot !== undefined) {
    check(path.isAbsolute(hostRoot) && (!windows || /^[a-z]:[\\/]/i.test(hostRoot)), 'HER_INSTALL_ROOT must be absolute');
  }
  const runDir = safe(opts['run-dir']);
  const bin = tool(opts.bin);
  const s = {
    runId: randomUUID(), platform: process.platform, runDir, evidenceDir: safe(opts['evidence-dir']),
    statePath: safe(opts.state || path.join(runDir, 'state.json')), bin,
    httpBin: opts['http-bin'] ? tool(opts['http-bin']) : null,
    modelDir: opts['model-dir'] ? safe(opts['model-dir']) : null,
    profile: 'sherpa', status: 'starting', detail: '', startup: [], pid: null, port: null, creationTime: null,
  };
  layout(s);
  ancestors(runDir, true);
  check(s.httpBin !== bin, 'Use a distinct HTTP fixture');
  for (const dir of [runDir, s.evidenceDir]) check(!stat(dir), 'Use new output directories');
  if (opts.cli !== undefined) checkDevelopment(s, tool(opts.cli), hostRoot);
  for (const dir of [runDir, s.evidenceDir]) {
    fs.mkdirSync(path.dirname(dir), { recursive: true, mode: 0o700 });
    fs.mkdirSync(safe(dir), { mode: 0o700 });
  }
  for (const name of ['install', 'home', 'tmp', 'model']) fs.mkdirSync(safe(path.join(runDir, name)), { mode: 0o700 });
  try {
    s.commit = opts.commit || revision(s);
    check(/^[a-f\d]{7,64}$/i.test(s.commit), 'Invalid commit SHA');
    s.serverSha256 = s.binSha256 = digest(bin);
    s.model = prepareModel(s);
    save(s);
    // Verify process observation is available before creating a long-lived listener.
    if (windows) {
      const probe = powershell(s, "(Get-CimInstance Win32_Process -Filter ('ProcessId=' + $PID)).CreationDate.ToUniversalTime().Ticks");
      check(/^\d+$/.test(probe), 'CIM creation time unavailable');
    } else {
      fs.accessSync('/proc/self/stat', fs.constants.R_OK);
      fs.accessSync('/proc/sys/kernel/random/boot_id', fs.constants.R_OK);
    }
    await start(s, health);
    s.status = 'pass';
    save(s);
    return manifest(s);
  } catch (e) {
    s.status = e instanceof Blocked ? 'blocked' : 'fail';
    s.detail = reason(e);
    if (s.pid && s.creationTime) await stop(s);
    save(s);
    throw e;
  }
}

function inventory(dir, deleting) {
  const proofs = {};
  function walk(current) {
    for (const name of fs.readdirSync(current)) {
      const file = safe(path.join(current, name));
      const lower = name.toLowerCase();
      if (markers.includes(lower) || /^\.verify-her-.*-owned\.json$/.test(lower)) {
        check(deleting && file === path.join(dir, marker), 'Foreign ownership marker');
      }
      if (lower === 'proof.json') {
        check(!deleting, 'Proof in run tree, refusing cleanup');
        proofs[path.relative(dir, file)] = digest(file);
      }
      if (stat(file).isDirectory()) walk(file);
    }
  }
  walk(dir);
  return proofs;
}
export async function cleanup(s) {
  const receipt = { runId: s.runId, status: 'fail', port: s.port };
  const output = path.join(s.evidenceDir, 'cleanup.json');
  try {
    check(!s.pendingLaunch, 'Unresolved server launch, refusing cleanup');
    inventory(s.runDir, true);
    const proofs = inventory(s.evidenceDir, false);
    receipt.terminated = await stop(s);
    if (s.port) {
      if (windows) {
        const count = powershell(s, "@(Get-CimInstance -Namespace root/StandardCimv2 -ClassName MSFT_NetTCPConnection -Filter 'State=2 AND LocalPort=" + s.port + "').Count");
        check(count === '0', 'Windows still reports a listener');
      }
      check(await reserve(s.port) === s.port, 'Listener still occupied');
    }
    receipt.portFree = s.port ? true : null;
    check(isDeepStrictEqual(load(s.statePath), s), 'State changed during cleanup');
    inventory(s.runDir, true);
    fs.rmSync(s.runDir, { recursive: true, maxRetries: 3, retryDelay: 100 });
    check(!stat(s.runDir), 'Run directory remains');
    check(isDeepStrictEqual(proofs, inventory(s.evidenceDir, false)), 'Retained proofs changed');
    receipt.proofs = proofs;
    receipt.status = 'pass';
    write(output, receipt);
    return receipt;
  } catch (e) {
    write(output, { ...receipt, status: 'fail', detail: reason(e) });
    throw e;
  }
}
