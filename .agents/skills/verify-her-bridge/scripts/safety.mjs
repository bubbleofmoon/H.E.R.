import fs from 'node:fs';
import path from 'node:path';
import { spawn, spawnSync } from 'node:child_process';
import { createHash, randomUUID } from 'node:crypto';
import { once } from 'node:events';
import { setTimeout as delay } from 'node:timers/promises';

const windows = process.platform === 'win32';
export const marker = '.verify-her-bridge-owned.json';
const markers = [marker, '.verify-her-owned.json', '.verify-her-offline-owned.json', '.verify-her-voice-owned.json'];
const names = ['qqbot', 'qqbot-rust', 'qqbot-archive', 'qqbot-quarantine', 'her-vault', 'her-orch/relay'];
const protectedRoots = windows ? names.map(n => 'C:/' + n)
  : ['/', '/opt/', '/root/'].flatMap(prefix => names.map(n => prefix + n));
const selectors = ['HER_INSTALL_ROOT', 'HER_RUNTIME_ROOT', 'HER_DATA_DIR', 'HER_HOME', 'HER_STATE_DIR', 'HER_CONFIG'];
const key = p => windows ? p.toLowerCase() : p;
export const hash = bytes => createHash('sha256').update(bytes).digest('hex');
export const digest = file => hash(fs.readFileSync(file));

export function check(ok, reason) {
  if (!ok) throw Object.assign(Error(reason), { safeReason: reason });
}
export function blocked(reason) {
  throw Object.assign(Error(reason), { safeReason: reason, blocked: true });
}
export const reason = e => e.safeReason || 'Fixture operation failed (' + (e.code ?? 'invalid data') + ')';

function local(p) {
  check(typeof p === 'string' && p.trim() && !/^[\\/]{2}/.test(p.trim()), 'Missing or nonlocal path');
  const full = path.resolve(p);
  check(!/^[\\/]{2}/.test(full) && (!windows || (/^[a-z]:\\/i.test(full) &&
    !/:|[. ](?:\\|$)/.test(full.slice(2)))), 'Unsafe resolved path');
  return full;
}
export function physical(p) {
  try { return local(fs.realpathSync.native(p)); }
  catch (e) {
    if (e.code !== 'ENOENT' || path.dirname(p) === p) throw e;
    return path.join(physical(path.dirname(p)), path.basename(p));
  }
}
export function overlaps(a, b) {
  const inside = (p, root) => {
    const rel = path.relative(key(root), key(p));
    return !path.isAbsolute(rel) && rel !== '..' && !rel.startsWith('..' + path.sep);
  };
  return inside(a, b) || inside(b, a);
}
function unprotected(full, real) {
  for (const p of [full, real]) {
    check(p !== path.parse(p).root &&
      !/(^|\/)(qqbot(-rust|-archive|-quarantine)?|her-vault|her-orch\/relay)(\/|$)/i.test(p.replaceAll('\\', '/')),
    'Protected location');
  }
  for (const root of [...protectedRoots, ...selectors.map(k => process.env[k])]) {
    if (!root) continue;
    const lexical = local(root);
    for (const p of [full, real]) check(!overlaps(p, lexical), 'Protected root overlap');
    try {
      const resolved = physical(lexical);
      for (const p of [full, real]) check(!overlaps(p, resolved), 'Protected root alias');
    } catch (e) {
      if (e.code !== 'EACCES' || windows || !protectedRoots.includes(root) || !root.startsWith('/root/')) throw e;
    }
  }
}
export function plain(p) {
  const full = local(p);
  for (let part = full; part !== path.dirname(part); part = path.dirname(part)) {
    const st = fs.lstatSync(part, { throwIfNoEntry: false });
    check(!st || st.isDirectory() || (part === full && st.isFile() && st.nlink === 1), 'Link or special file refused');
  }
  check(key(full) === key(physical(full)), 'Redirected path');
  return full;
}
export function safe(p, evidence = false) {
  const full = local(p);
  const real = physical(full);
  unprotected(full, real);
  if (evidence) {
    for (let dir of [full, real]) {
      for (;;) {
        for (const name of markers) {
          check(!fs.lstatSync(path.join(dir, name), { throwIfNoEntry: false }), 'Evidence inside owned run');
        }
        if (path.dirname(dir) === dir) break;
        dir = path.dirname(dir);
      }
    }
  }
  return plain(full);
}
export function tool(candidate) {
  const full = local(candidate);
  const resolved = physical(full);
  unprotected(full, resolved);
  if (!fs.existsSync(resolved)) blocked('Executable prerequisite unavailable');
  check(!resolved.includes(path.delimiter) && fs.statSync(resolved).isFile(), 'Invalid tool executable');
  fs.accessSync(resolved, fs.constants.X_OK);
  return resolved;
}
export function read(p) {
  return JSON.parse(fs.readFileSync(plain(p), 'utf8'));
}
export function write(p, value) {
  const dest = plain(p);
  const tmp = dest + '.' + randomUUID();
  fs.mkdirSync(path.dirname(dest), { recursive: true, mode: 0o700 });
  fs.writeFileSync(tmp, JSON.stringify(value, null, 2) + '\n', { flag: 'wx', mode: 0o600 });
  fs.renameSync(tmp, dest);
}
export function files(dir, runId) {
  const top = path.join(dir, marker);
  function walk(parent) {
    return fs.readdirSync(parent).flatMap(name => {
      const p = plain(path.join(parent, name));
      if (runId) {
        check(name.toLowerCase() !== 'proof.json', 'Run contains evidence');
        if (/^\.verify-.*-owned\.json$/i.test(name)) {
          check(p === top && read(p).runId === runId, 'Foreign ownership marker');
        }
      }
      return fs.statSync(p).isDirectory() ? walk(p) : [p];
    });
  }
  return walk(plain(dir));
}

function shell() {
  return tool(path.join(local(process.env.SystemRoot), 'System32/WindowsPowerShell/v1.0/powershell.exe'));
}
function base(tools) {
  const system = windows ? { SystemRoot: local(process.env.SystemRoot), WINDIR: local(process.env.SystemRoot) } : {};
  return { ...system, PATH: [...new Set(tools.map(p => path.dirname(tool(p))))].join(path.delimiter),
    HER_TEST_BLOCK_PUBLIC_HOSTS: '1', TZ: 'UTC' };
}
export function env(s) {
  const home = path.join(s.runDir, 'home');
  const tmp = path.join(s.runDir, 'tmp');
  return { ...base([process.execPath, s.cli]), HOME: home, USERPROFILE: home, APPDATA: home,
    LOCALAPPDATA: home, TEMP: tmp, TMP: tmp, TMPDIR: tmp, HER_INSTALL_ROOT: s.installRoot,
    HER_VERIFY_RUN_ID: s.runId };
}
export function revision() {
  for (const dir of (process.env.PATH || '').split(path.delimiter)) {
    if (!path.isAbsolute(dir) || /^[\\/]{2}/.test(dir)) continue;
    const candidate = path.join(dir, windows ? 'git.exe' : 'git');
    if (!fs.existsSync(candidate)) continue;
    const git = tool(candidate);
    const r = spawnSync(git, ['rev-parse', 'HEAD'], { env: base([git]), windowsHide: true, encoding: 'utf8' });
    if (r.status === 0) return r.stdout.trim();
    break;
  }
  blocked('Supply --commit or run from a Git checkout with validated git');
}
export function candidate(s) {
  check(fs.existsSync(s.cli) && tool(s.cli) === s.cli && digest(s.cli) === s.executableSha256, 'CLI integrity failure');
  return s.cli;
}
export function guard(s) {
  const clean = env(s);
  delete clean.HER_INSTALL_ROOT;
  const hosts = [clean];
  if (process.env.HER_INSTALL_ROOT !== undefined) hosts.push({ ...clean, HER_INSTALL_ROOT: process.env.HER_INSTALL_ROOT });
  for (const childEnv of hosts) {
    for (const root of [s.runDir, s.evidenceDir, s.runtimeRoot]) {
      const r = spawnSync(candidate(s), ['install-root', 'check-development', '--runtime-root', root],
        { windowsHide: true, env: childEnv, encoding: 'utf8' });
      check(r.status === 0 && JSON.parse(r.stdout).ok === true, 'Development root refused');
    }
  }
}

export function identity(pid) {
  check(Number.isSafeInteger(pid) && pid > 1, 'Invalid PID');
  if (windows) {
    const ps = shell();
    const command = "$ErrorActionPreference='Stop'; $p=Get-CimInstance Win32_Process -Filter 'ProcessId=" +
      pid + "'; if ($p) { $p.CreationDate.ToUniversalTime().Ticks.ToString() }";
    const r = spawnSync(ps, ['-NoProfile', '-NonInteractive', '-Command', command],
      { windowsHide: true, env: base([ps]), encoding: 'utf8' });
    check(r.status === 0 && /^\d*$/.test(r.stdout.trim()), 'CIM creation time unavailable');
    return r.stdout.trim() || null;
  }
  if (process.platform !== 'linux') blocked('Process ownership needs Windows or Linux');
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
export function alive(proc) {
  check(proc?.creationTime && identity(proc.pid) === proc.creationTime, 'Process identity mismatch');
}
export async function stop(proc) {
  check(proc.creationTime, 'Missing creation stamp');
  const current = identity(proc.pid);
  if (!current) return;
  check(current === proc.creationTime, 'Reused PID, refusing termination');
  process.kill(proc.pid, 'SIGTERM');
  for (let n = 0; n < 40; n++) {
    await delay(125);
    if (!identity(proc.pid)) return;
  }
  check(false, 'Recorded process still present');
}
export async function start(s, role, args, binding = null) {
  const exe = role === 'world' ? tool(process.execPath) : candidate(s);
  const childEnv = { ...env(s), ...binding };
  const fd = fs.openSync(plain(path.join(s.runDir, role + '.log')), 'a', 0o600);
  let child;
  try {
    child = spawn(exe, args, { windowsHide: true, detached: !binding, env: childEnv,
      cwd: s.runDir, stdio: binding ? ['pipe', 'pipe', fd] : ['ignore', fd, fd] });
  } catch (e) {
    throw Object.assign(e, { spawnFailed: true });
  } finally { fs.closeSync(fd); }
  try {
    await once(child, 'spawn');
  } catch (e) {
    throw Object.assign(e, { spawnFailed: true });
  }
  if (!binding) child.unref();
  let creationTime;
  try {
    for (let i = 0; i < 3; i++) {
      if (i) await delay(100);
      if (child.exitCode !== null || child.signalCode) break;
      try { creationTime = identity(child.pid); } catch (e) { if (i === 2) throw e; }
      if (creationTime) break;
    }
    check(creationTime, 'Cannot capture creation stamp for ' + role + ' PID ' + child.pid);
    return { child, proc: { role, pid: child.pid, creationTime } };
  } catch (e) {
    child.stdin?.end();
    if (child.exitCode === null && !child.signalCode) {
      const message = 'Unable to establish ownership of ' + role + ' PID ' + child.pid + ', refusing termination';
      throw Object.assign(Error(message), { safeReason: message, ambiguous: true });
    }
    throw Object.assign(e, { childExited: true });
  }
}
