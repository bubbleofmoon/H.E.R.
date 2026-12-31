import fs from 'node:fs';
import path from 'node:path';
import { spawnSync } from 'node:child_process';
import { createHash, randomUUID } from 'node:crypto';
import { fileURLToPath } from 'node:url';

export const repo = fileURLToPath(new URL('../../../../', import.meta.url));

export const windows = process.platform === 'win32';
export const marker = '.verify-her-ui-owned.json';
const ownership = /^\.verify-.*-owned\.json$/i;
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
export function reason(e) {
  if (e.safeReason) return e.safeReason;
  if (e.name === 'TimeoutError') return 'Timed out waiting for the recorded step';
  return 'Fixture operation failed (' + (/^E[A-Z_]+$/.test(e.code) ? e.code : 'invalid data') + ')';
}

export function local(p) {
  check(typeof p === 'string' && p.trim() && !/(^|[\\/])\.\.([\\/]|$)/.test(p) &&
    !p.includes('\0') && !/^[\\/]{2}/.test(p.trim()), 'Missing or nonlocal path');
  check(!windows || !/^[a-z]:(?![\\/])/i.test(p), 'Drive-relative path');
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
    if (root === undefined) continue;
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
export function safe(p) {
  const full = plain(p);
  const real = physical(full);
  unprotected(full, real);
  for (const checkout of [path.resolve(repo), physical(repo)]) {
    check(!overlaps(full, checkout) && !overlaps(real, checkout), 'Checkout overlap');
  }
  return full;
}

export function validate(s) {
  const run = safe(s.runDir);
  const evidence = safe(s.evidenceDir);
  const state = safe(s.statePath);
  check(run === s.runDir && evidence === s.evidenceDir && state === s.statePath &&
    path.dirname(state) === run && /^[\w-]+\.json$/i.test(path.basename(state)) &&
    !/^(proof|manifest)\.json$/i.test(path.basename(state)), 'Use a dedicated JSON state directly inside run');
  check(!overlaps(run, evidence) && !overlaps(run, s.cli) && !overlaps(evidence, s.cli) &&
    s.runtimeRoot === path.join(run, 'runtime') && s.installRoot === path.join(run, 'install'),
  'Run, evidence and CLI must be disjoint with fixed runtime and install roots');
  for (const name of ['runtime', 'install', 'home', 'tmp']) plain(path.join(run, name));
  for (const start of [run, evidence]) {
    for (let dir = start; ; dir = path.dirname(dir)) {
      if (fs.existsSync(dir)) {
        for (const name of fs.readdirSync(dir)) {
          if (start === evidence) {
            check(!ownership.test(name), 'Evidence inside an owned run');
            if (dir !== evidence && name.toLowerCase() === 'manifest.json') {
              check(typeof read(path.join(dir, name))?.runId !== 'string', 'Nested verification evidence');
            }
          } else if (dir !== run && ownership.test(name)) check(false, 'Nested verification run');
          else if (name.toLowerCase() === 'manifest.json') {
            check(typeof read(path.join(dir, name))?.runId !== 'string', 'Run inside verification evidence');
          }
        }
      }
      if (path.dirname(dir) === dir) break;
    }
  }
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
  return JSON.parse(fs.readFileSync(plain(p), 'utf8').replace(/^\uFEFF/, ''));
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
        if (ownership.test(name)) {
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
    HER_VERIFY_RUN_ID: s.runId, HER_TASK_SCHEDULER_FILE: path.join(s.runDir, 'scheduler.xml') };
}
export function revision() {
  for (const dir of (process.env.PATH || '').split(path.delimiter)) {
    if (!path.isAbsolute(dir) || /^[\\/]{2}/.test(dir)) continue;
    const candidate = path.join(local(dir), windows ? 'git.exe' : 'git');
    if (!fs.existsSync(candidate)) continue;
    const git = tool(candidate);
    const r = spawnSync(git, ['rev-parse', 'HEAD'], { env: base([git]), cwd: repo, windowsHide: true, encoding: 'utf8' });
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
  const exe = candidate(s);
  const clean = env(s);
  delete clean.HER_INSTALL_ROOT;
  // Leave the default install root visible for the first guard.
  const hosts = [clean];
  if (process.env.HER_INSTALL_ROOT !== undefined) hosts.push({ ...clean, HER_INSTALL_ROOT: process.env.HER_INSTALL_ROOT });
  for (const childEnv of hosts) {
    for (const root of [s.runDir, s.evidenceDir, s.runtimeRoot]) {
      const r = spawnSync(exe, ['install-root', 'check-development', '--runtime-root', root],
        { windowsHide: true, env: childEnv, timeout: 15000, encoding: 'utf8' });
      check(r.status === 0 && JSON.parse(r.stdout).ok === true, 'Development root refused');
    }
  }
}

function inspectWindows(s, port) {
  const ps = shell();
  const command = "$ErrorActionPreference='Stop'; $p=Get-CimInstance Win32_Process -Filter 'ProcessId=" +
    s.pid + "'; if ($p) { " +
    "if ($p.ExecutablePath -ne $env:HER_VERIFY_IMAGE -or -not $p.CommandLine.Contains($env:HER_VERIFY_RUNTIME)) {exit 4}; " +
    (port ?
      "$tcp=Get-CimInstance -Namespace root/StandardCimv2 -ClassName MSFT_NetTCPConnection -Filter 'LocalPort=" +
      port + " AND State=2'; if (@($tcp).Count -ne 1 -or $tcp.OwningProcess -ne $p.ProcessId) {exit 3}; " : '') +
    "$p.CreationDate.ToUniversalTime().Ticks.ToString() }";
  const r = spawnSync(ps, ['-NoProfile', '-NonInteractive', '-Command', command],
    { windowsHide: true, env: { ...base([ps]), HER_VERIFY_IMAGE: s.cli, HER_VERIFY_RUNTIME: s.runtimeRoot },
      encoding: 'utf8', timeout: 15000 });
  check(r.status === 0 && /^\d*$/.test(r.stdout.trim()), 'CIM identity or listener check failed');
  return r.stdout.trim() || null;
}

function ownsSocket(dir, port) {
  const rows = fs.readFileSync(dir + '/net/tcp', 'utf8').trim().split('\n').slice(1);
  const listeners = rows.map(row => row.trim().split(/\s+/))
    .filter(cols => cols[3] === '0A' && parseInt(cols[1].split(':')[1], 16) === port);
  check(listeners.length === 1, 'Expected one listening socket');
  const socket = 'socket:[' + listeners[0][9] + ']';
  return fs.readdirSync(dir + '/fd').some(fd => {
    try { return fs.readlinkSync(dir + '/fd/' + fd) === socket; }
    catch (e) {
      if (['ENOENT', 'ESRCH'].includes(e.code)) return false;
      throw e;
    }
  });
}

export function identity(s, listener = false) {
  const { pid, port } = s;
  check(Number.isSafeInteger(pid) && pid > 1 && Number.isInteger(port) && port > 0 && port <= 65535,
    'Invalid PID or port');
  if (windows) return inspectWindows(s, listener && port);
  if (process.platform !== 'linux') blocked('Use Windows or Linux');
  const dir = '/proc/' + pid;
  try {
    const stat = fs.readFileSync(dir + '/stat', 'utf8');
    const fields = stat.slice(stat.lastIndexOf(')') + 2).split(' ');
    if (fields[0] === 'Z') return null;
    check(/^\d+$/.test(fields[19]), 'Invalid process creation stamp');
    const exe = fs.readlinkSync(dir + '/exe');
    const args = fs.readFileSync(dir + '/cmdline', 'utf8').split('\0');
    check(exe === s.cli && args.includes(s.runtimeRoot) && args.includes('--console-serve'),
      'Unexpected process image or runtime');
    if (listener) check(ownsSocket(dir, port), 'Listener owner mismatch');
    return fs.readFileSync('/proc/sys/kernel/random/boot_id', 'utf8').trim() + ':' + fields[19];
  } catch (e) {
    if (['ENOENT', 'ESRCH'].includes(e.code)) return null;
    throw e;
  }
}
