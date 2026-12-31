#!/usr/bin/env node
import fs from 'node:fs';
import path from 'node:path';
import { spawnSync } from 'node:child_process';
import { createHash, randomUUID } from 'node:crypto';
import { fileURLToPath } from 'node:url';

const win = process.platform === 'win32';
const { join, resolve, dirname, basename } = path;
const marker = '.verify-her-offline-owned.json';
const markers = [marker, '.verify-her-owned.json'];
const protectedNames = ['qqbot', 'qqbot-rust', 'qqbot-archive', 'qqbot-quarantine', 'her-vault'];
const selectors = ['HER_INSTALL_ROOT', 'HER_RUNTIME_ROOT', 'HER_DATA_DIR', 'HER_HOME', 'HER_STATE_DIR', 'HER_CONFIG'];
const shim = win ? 'gh.cmd' : 'gh';
const hash = bytes => createHash('sha256').update(bytes).digest('hex');
const digest = file => hash(fs.readFileSync(file));
const read = file => fs.readFileSync(file, 'utf8');
const json = file => JSON.parse(read(file));
const stat = file => fs.lstatSync(file, { throwIfNoEntry: false });
const mkdir = dir => fs.mkdirSync(dir, { recursive: true, mode: 0o700 });
const same = (a, b) => path.relative(a, b) === '';
const within = (parent, child) => {
  const rel = path.relative(parent, child);
  return !path.isAbsolute(rel) && rel !== '..' && !rel.startsWith('..' + path.sep);
};
const overlaps = (a, b) => within(a, b) || within(b, a);
const required = (ok, reason) => { if (!ok) throw new Error(reason); };
class Blocked extends Error {}
const need = (ok, reason) => { if (!ok) throw new Blocked(reason); };

// Preserve missing suffixes when an existing ancestor is redirected.
function real(file) {
  try {
    return fs.realpathSync.native(file);
  } catch (e) {
    if (e.code !== 'ENOENT' || dirname(file) === file) throw e;
    return join(real(dirname(file)), basename(file));
  }
}

function protectedPath(file) {
  return file.toLowerCase().split(/[\\/]/).some(part => protectedNames.includes(part)) ||
    /(^|[\\/])c:[\\/]her-orch[\\/]relay([\\/]|$)/i.test(file);
}

function protectedRoots() {
  const roots = protectedNames.map(name => resolve(win ? 'C:/' : '/', name));
  if (win) roots.push(resolve('C:/her-orch/relay'));
  else roots.push('/opt/qqbot', '/root/her-vault');
  for (const name of selectors) {
    const value = process.env[name]?.trim();
    if (value) {
      required(!/^[\\/]{2}/.test(value), 'Nonlocal runtime selector');
      roots.push(resolve(value));
    }
  }
  const paths = new Set(roots);
  for (const root of roots) {
    try {
      paths.add(real(root));
    } catch (e) {
      // Unprivileged Linux users may lack traversal rights on /root.
      if (e.code !== 'EACCES' || root !== '/root/her-vault') throw e;
    }
  }
  return [...paths];
}

function plain(file) {
  required(file && !/^[\\/]{2}/.test(file) && !protectedPath(file), 'Use an unprotected local path');
  const full = resolve(file);
  const root = path.parse(full).root;
  required(!root.startsWith('\\\\') && full !== root && !protectedPath(full), 'Invalid or protected root');
  let current = root;
  for (const part of full.slice(root.length).split(path.sep)) {
    required(!win || !/[:]|[. ]$/.test(part), 'Unsafe path');
    current = join(current, part);
    const entry = stat(current);
    required(!entry?.isSymbolicLink(), 'Redirected path');
    if (entry && win) required(same(current, fs.realpathSync.native(current)), 'Aliased path');
  }
  return full;
}

function validate(s) {
  const protectedDirs = protectedRoots();
  const roots = [s.repo, s.run, s.evidence];
  for (const [i, dir] of roots.entries()) {
    required(plain(dir) === dir && !roots.slice(i + 1).some(other => overlaps(dir, other)), 'Overlapping roots');
    for (const candidate of [dir, real(dir)]) {
      required(!protectedPath(candidate) && !protectedDirs.some(root => overlaps(candidate, root)), 'Protected root overlap');
    }
  }
  required(!s.run.includes(path.delimiter) && (!win || !/[&|<>^%!()"]/.test(s.run)), 'Unsafe shim path');
  required(/^[\w.-]{1,96}$/.test(s.runId) && (!process.env.HER_VERIFY_RUN_ID ||
    process.env.HER_VERIFY_RUN_ID === s.runId), 'Run ID mismatch');
}

function write(file, value) {
  plain(file);
  const tmp = file + '.' + randomUUID();
  fs.writeFileSync(tmp, typeof value === 'string' ? value : JSON.stringify(value, null, 2) + '\n',
    { flag: 'wx', mode: 0o600 });
  fs.renameSync(tmp, file);
}

function executable(file, roots) {
  const full = resolve(file);
  const check = candidate => required(!/^[\\/]{2}/.test(candidate) && !candidate.includes(path.delimiter) &&
    !protectedPath(candidate) && !roots.some(root => within(root, candidate)), 'Unsafe tool path');
  check(full);
  try {
    check(fs.realpathSync.native(dirname(full)));
    const target = fs.realpathSync.native(full);
    check(target);
    need(stat(target)?.isFile(), 'Expected a regular tool executable');
    fs.accessSync(target, fs.constants.X_OK);
  } catch (e) {
    if (['ENOENT', 'ENOTDIR', 'EACCES'].includes(e.code)) throw new Blocked('Tool unavailable');
    throw e;
  }
  // Keep the validated launcher name for Python virtual environments and shell lookup.
  return full;
}

function find(name, dirs, roots) {
  for (const dir of dirs) {
    if (!path.isAbsolute(dir) || /^[\\/]{2}/.test(dir) || /[\\/]WindowsApps(?:[\\/]|$)/i.test(dir)) continue;
    try {
      return executable(join(dir, win ? name + '.exe' : name), roots);
    } catch { /* Try the next installed tool. */ }
  }
  return null;
}

function tools(args) {
  const roots = protectedRoots();
  const dirs = (process.env.PATH || '').split(path.delimiter).map(d => d.replace(/^"|"$/g, ''));
  const get = name => find(name, dirs, roots);
  if (args.python) {
    required(/^(python|python3)(\.exe)?$/i.test(basename(args.python)), 'Use python or python3 for the shell launcher');
  }
  const python = args.python ? executable(args.python, roots) : get('python') || get('python3');
  const git = get('git');
  const shell = win ? get('powershell') : get('bash');
  const powershell = win ? shell : get('pwsh');
  const selected = args.gitleaks || process.env.HER_GITLEAKS;
  const scanner = selected ? executable(selected, roots) : get('gitleaks');
  const bench = args['memory-bench'] ? executable(args['memory-bench'], roots) : null;
  return { python, git, shell, powershell, scanner, bench };
}

function environment(s) {
  const { run, tools: t } = s;
  const bin = join(run, 'bin');
  const home = join(run, 'home');
  const tmp = join(run, 'tmp');
  const dirs = [bin, ...[t.python, t.git, t.shell, t.powershell].filter(Boolean).map(dirname)];
  const env = {
    HOME: home, USERPROFILE: home, APPDATA: home, LOCALAPPDATA: home,
    TEMP: tmp, TMP: tmp, TMPDIR: tmp, LANG: 'C.UTF-8', LC_ALL: 'C.UTF-8',
    HER_VERIFY_RUN_ID: s.runId, HER_TEST_BLOCK_PUBLIC_HOSTS: '1',
    HER_USAGE_SCRIPT: join(run, 'absent-usage.py'), CARGO_NET_OFFLINE: 'true',
    GIT_TERMINAL_PROMPT: '0', GIT_CONFIG_NOSYSTEM: '1', GIT_OPTIONAL_LOCKS: '0',
    GIT_ALLOW_PROTOCOL: 'file', GIT_NO_LAZY_FETCH: '1',
    HER_CAPTURE_LOG: join(run, 'gh.jsonl'), HER_PYTHON: t.python || '',
    POWERSHELL_TELEMETRY_OPTOUT: '1', DOTNET_CLI_TELEMETRY_OPTOUT: '1',
  };
  if (t.scanner) env.HER_GITLEAKS = t.scanner;
  if (win) {
    for (const key of ['SystemRoot', 'WINDIR', 'ComSpec', 'ProgramFiles', 'ProgramFiles(x86)', 'ProgramData', 'SystemDrive']) {
      if (process.env[key]) env[key] = process.env[key];
    }
    // Supply the profile variables that Windows process creation can otherwise fill from the parent.
    Object.assign(env, { HOMEDRIVE: home.slice(0, 2), HOMEPATH: home.slice(2), LOGONSERVER: 'offline',
      USERDOMAIN: 'offline', USERNAME: 'fixture', PATHEXT: '.COM;.EXE;.BAT;.CMD' });
  }
  env.PATH = [...new Set(dirs)].join(path.delimiter);
  return env;
}

const launcher = win
  ? '@echo off\n"%HER_PYTHON%" -I -B "%~dp0capture.py" %*\nexit /b %errorlevel%\n'
  : '#!/bin/sh\nexec "$HER_PYTHON" -I -B "$(dirname "$0")/capture.py" "$@"\n';
const capture = `import json, os, sys
with open(os.environ["HER_CAPTURE_LOG"], "a", encoding="utf-8") as log:
    print(json.dumps(sys.argv[1:]), file=log)
`;
const isolated = ['-I', '-B', '-X', 'utf8'];
const ps = ['-NoProfile', '-NonInteractive', '-ExecutionPolicy', 'Bypass'];

function run(s, exe, args, { cwd = s.run, input = '', action, expected = 0 } = {}) {
  need(exe, 'Missing executable');
  const r = spawnSync(exe, args, {
    cwd, env: environment(s), input, encoding: 'utf8', windowsHide: true, maxBuffer: 16 * 1024 * 1024,
  });
  const record = { action, exit: r.status, expected, signal: r.signal, error: r.error?.code };
  if (action) s.actions.push(record);
  if (r.pid) {
    s.children.started++;
    if (r.status !== null || r.signal) s.children.reaped++;
    if (r.error || r.signal) s.uncertain = true;
  }
  if (r.error) throw new Blocked('Child launch or capture failed');
  if (expected !== null) required(r.status === expected, (action || basename(exe)) + ' exit mismatch');
  return r;
}

function git(s, cwd, ...args) {
  return run(s, s.tools.git, args, { cwd }).stdout.trim();
}

function commit(s) {
  const top = git(s, s.repo, 'rev-parse', '--show-toplevel');
  required(same(top, s.repo), 'Expected a checkout root');
  return git(s, s.repo, 'rev-parse', '--verify', 'HEAD^{commit}');
}

function checkEvidenceAncestors(evidence) {
  for (const start of new Set([evidence, real(evidence)])) {
    for (let dir = dirname(start); ; dir = dirname(dir)) {
      required(!markers.some(name => stat(join(dir, name))), 'Evidence inside another run');
      if (dir === dirname(dir)) break;
    }
  }
}

function launch(args) {
  const s = {
    run: plain(args['run-dir']), evidence: plain(args['evidence-dir']), repo: plain(args['repo-root'] || process.cwd()),
    runId: process.env.HER_VERIFY_RUN_ID || randomUUID(), tools: tools(args),
  };
  validate(s);
  checkEvidenceAncestors(s.evidence);
  for (const dir of [s.run, s.evidence]) required(!stat(dir) || !fs.readdirSync(dir).length, 'Use fresh empty roots');
  required(stat(join(s.repo, 'scripts', 'scan-public.py'))?.isFile(), 'Expected HER sources');
  need(s.tools.git, 'Git required');
  mkdir(s.run);
  mkdir(s.evidence);
  s.children = { started: 0, reaped: 0 };
  for (const dir of ['tmp', 'home', 'bin', 'fixture']) fs.mkdirSync(join(s.run, dir), { mode: 0o700 });
  write(join(s.run, 'bin', shim), launcher);
  if (!win) fs.chmodSync(join(s.run, 'bin', shim), 0o700);
  write(join(s.run, 'bin', 'capture.py'), capture);
  write(join(s.run, 'gh.jsonl'), '');
  s.repoCommit = commit(s);
  git(s, join(s.run, 'fixture'), 'init', '-q', '-b', 'main');
  const state = join(s.run, 'state.json');
  const { children, ...settings } = s;
  write(state, settings);
  write(join(s.run, 'children.json'), children);
  const ownership = { runId: s.runId, repoCommit: s.repoCommit, stateSha256: digest(state) };
  write(join(s.run, marker), ownership);
  write(join(s.evidence, 'manifest.json'), ownership);
  console.log(JSON.stringify({ state, runId: s.runId, commit: s.repoCommit }));
  locked(s, () => doctor(s));
}

function owned(file) {
  const state = plain(file);
  const resolvedState = real(state);
  for (const root of protectedRoots()) {
    required(!overlaps(state, root) && !overlaps(resolvedState, root), 'Protected path overlap');
  }
  const s = json(state);
  validate(s);
  required(same(state, join(s.run, 'state.json')), 'Unexpected state location');
  for (const target of [join(s.run, marker), join(s.evidence, 'manifest.json')]) {
    const m = json(plain(target));
    required(m.runId === s.runId && m.repoCommit === s.repoCommit && m.stateSha256 === digest(state), 'Ownership mismatch');
  }
  s.children = json(plain(join(s.run, 'children.json')));
  required(Number.isSafeInteger(s.children.started) && s.children.started > 0 &&
    s.children.started === s.children.reaped, 'Incomplete child receipts');
  return s;
}

function health(s) {
  const t = s.tools;
  const roots = protectedRoots();
  for (const file of Object.values(t)) {
    if (file) required(executable(file, roots) === file, 'Unexpected tool path');
  }
  const fixture = join(s.run, 'fixture');
  for (const name of ['home', 'tmp', 'bin', 'fixture/.git']) {
    required(stat(plain(join(s.run, name)))?.isDirectory(), 'Missing fixture directory');
  }
  const bin = join(s.run, 'bin');
  required(fs.readdirSync(bin).sort().join() === ['capture.py', shim].sort().join() &&
    read(plain(join(bin, shim))) === launcher && read(plain(join(bin, 'capture.py'))) === capture,
    'Mock changed');
  required(stat(plain(join(s.run, 'gh.jsonl')))?.nlink === 1, 'Invalid capture log');
  required(same(git(s, fixture, 'rev-parse', '--show-toplevel'), fixture) &&
    !git(s, fixture, 'remote') && commit(s) === s.repoCommit, 'Repository identity changed');
  need(t.python && t.shell, 'Python and platform shell required');
  const probe = String.raw`import json, os, runpy, shutil, sys
scanner = runpy.run_path(sys.argv[1])['gitleaks_path']()
guard = runpy.run_path(sys.argv[2])
command = guard['resolve_gh_command'](guard['LAUNCHERS']['ps1' if os.name == 'nt' else 'sh'])
keys = {k.upper() for k in os.environ}
print(json.dumps(dict(version=list(sys.version_info[:3]), keys=sorted(keys),
    scanner=str(scanner) if scanner else None, command=command,
    selected=shutil.which('python') or shutil.which('python3'),
    shim=shutil.which('gh'), block=os.environ.get('HER_TEST_BLOCK_PUBLIC_HOSTS'))))`;
  const py = JSON.parse(run(s, t.python, [...isolated, '-c', probe,
    join(s.repo, 'scripts', 'scan-public.py'), join(s.repo, 'scripts', 'gh-public.py')]).stdout);
  need(py.selected && same(real(executable(py.selected, roots)), real(t.python)), 'Launcher selects a different Python');
  if (!t.scanner && py.scanner) t.scanner = executable(py.scanner, roots);
  const allowed = Object.keys(environment(s)).map(k => k.toUpperCase());
  required(py.keys.every(k => allowed.includes(k) || k === 'SYSTEMROOT') &&
    !py.keys.some(k => /PROXY|TOKEN|API_KEY|PASSWORD|SECRET|CREDENTIAL/.test(k)) &&
    py.block === '1' && py.shim && same(py.shim, join(bin, shim)) &&
    py.command?.length === 1 && same(py.command[0], py.shim), 'Child isolation failed');
  need(py.version[0] === 3 && py.version[1] >= 11, 'Python 3.11+ required');
  need(Number(process.versions.node.split('.')[0]) >= 18, 'Node 18+ required');
  const version = (exe, args) => run(s, exe, args).stdout.trim().split(/\r?\n/)[0];
  const powershell = t.powershell ? version(t.powershell, [...ps, '-Command', '$PSVersionTable.PSVersion.ToString()']) : null;
  const scanner = t.scanner ? version(t.scanner, ['version']) : null;
  if (win) need(Number(powershell?.split('.')[0]) >= 5, 'Windows PowerShell required');
  return { node: process.version, python: py.version.join('.'), git: version(t.git, ['--version']),
    powershell, bash: win ? null : version(t.shell, ['--version']), gitleaks: scanner,
    memoryBench: t.bench ? 'available' : 'blocked', shimFirst: true,
    inheritedCredentialsOrProxies: false, fixtureRemoteCount: 0 };
}

function doctor(s) {
  const report = { runId: s.runId, commit: s.repoCommit };
  try {
    Object.assign(report, health(s), { status: 'pass' });
  } catch (e) {
    report.status = e instanceof Blocked ? 'blocked' : 'fail';
    report.reason = reason(e);
    process.exitCode = e instanceof Blocked ? 2 : 1;
  }
  write(join(s.evidence, 'doctor.json'), report);
  console.log(JSON.stringify(report));
}

function reason(e) {
  return e.code || (e.constructor === Error || e instanceof Blocked ? e.message : e.name);
}

function python(s, action, args, extra = {}) {
  return run(s, s.tools.python, [...isolated, ...args], { action, cwd: s.work, ...extra });
}

// Nested isolated Python interpreters ignore PYTHONDONTWRITEBYTECODE. Keep their imports disposable.
function mirror(s, build) {
  const root = join(s.work, 'source');
  const paths = ['scripts', '.gitleaks.toml', '.public-scan.json', '.githooks'];
  if (build) paths.push('her/src', 'her/tests', 'her/spec/tools-snowluma-safe.json');
  const files = git(s, s.repo, 'ls-files', '-z', '--', ...paths).split('\0').filter(Boolean);
  for (const rel of files) {
    if (rel.startsWith('her/') && !rel.endsWith('.rs') && !rel.endsWith('role_han_order.txt') &&
      !rel.endsWith('tools-snowluma-safe.json')) continue;
    const from = plain(join(s.repo, rel));
    const to = join(root, rel);
    mkdir(dirname(to));
    fs.copyFileSync(from, to);
  }
  if (build) {
    for (const dir of ['her/tests/fixtures', 'her-memory', 'her-voice']) {
      required(stat(join(s.repo, dir))?.isDirectory(), 'Missing source directory');
      mkdir(join(root, dir));
    }
  }
  return root;
}

function tests(s, names, root = s.repo) {
  const dir = join(root, 'scripts', 'tests');
  for (const entry of names) {
    const [name, ...filters] = entry.split(':');
    const pattern = 'test_' + name + '.py';
    const args = ['-m', 'unittest', 'discover', '-s', dir, '-p', pattern, ...filters.flatMap(k => ['-k', k])];
    const result = python(s, [pattern, ...filters].join(' '), args, { expected: null });
    const output = result.stderr + '\n' + result.stdout;
    const count = Number(output.match(/^Ran (\d+) tests? in /m)?.[1] || 0);
    const skipped = Number(output.match(/skipped=(\d+)/)?.[1] || 0);
    const failed = [...output.matchAll(/^(?:ERROR|FAIL): (\w+)/gm)].map(m => m[1]);
    const windowsSlots = win && pattern === 'test_cargo_slot.py';
    const status = result.status !== 0 || !count || !/^OK\b/m.test(output) || (windowsSlots && count !== 2) ? 'fail'
      : count === skipped ? 'not-run' : windowsSlots && skipped ? 'blocked' : 'pass';
    const summary = { suite: pattern, filters, exit: result.status, count, skipped, failed, status };
    s.observed.tests.push(summary);
    Object.assign(s.actions.at(-1), { count, skipped, status });
  }
}

function checkTests(s) {
  const suites = s.observed.tests;
  required(!suites.some(test => test.status === 'fail'), 'Unit test failure or empty discovery');
  need(!suites.some(test => win && test.suite === 'test_cargo_slot.py' && test.skipped),
    'Windows cargo-slot tests skipped. Check PowerShell and the C# compiler');
  need(!suites.some(test => test.status === 'not-run' && (win || test.suite !== 'test_cargo_slot.py')),
    'Required test suite entirely skipped');
}

function guards(s) {
  need(s.health.gitleaks, 'Gitleaks required for public scan');
  const digits = '8'.repeat(9);
  const clean = join(s.work, 'clean.md');
  const dirty = join(s.work, 'finding.md');
  write(clean, 'Synthetic offline review.\n');
  write(dirty, 'Fixture ' + digits + '\n');
  const scanner = join(s.repo, 'scripts', 'scan-public.py');
  const log = join(s.run, 'gh.jsonl');
  const calls = () => read(log).split(/\r?\n/).filter(Boolean).map(line => JSON.parse(line));
  const before = calls().length;
  const wrapper = join(s.repo, 'scripts', win ? 'gh-public.ps1' : 'gh-public.sh');
  const repo = 'bubbleofmoon/H.E.R.';
  for (const [body, expected] of [[clean, 0], [dirty, 1]]) {
    const scan = python(s, 'scan-public.py --stdin ' + basename(body), [scanner, '--stdin'],
      { input: read(body), expected });
    if (expected) required(scan.stdout.includes('digit <stdin>:1') &&
      !(scan.stdout + scan.stderr).includes(digits), 'Wrong or disclosed scan finding');
    const args = [...(win ? [...ps, '-File'] : []), wrapper, 'issue', 'comment', '1', '-R', repo, '--body-file', body];
    const result = run(s, s.tools.shell, args, { action: basename(wrapper) + ' issue comment 1 -R ' + repo +
      ' --body-file ' + basename(body), cwd: join(s.run, 'fixture'), expected });
    const records = calls();
    s.effects[expected ? 'callsAfterFinding' : 'callsAfterClean'] = records.length - before;
    required(records.length === before + 1, 'Unexpected capture count');
    const [command, subcommand, number, flag, slug, source, file, ...rest] = records[before];
    required(command === 'issue' && subcommand === 'comment' && number === '1' && flag === '--repo' &&
      slug === repo && source === '--body-file' && file && same(clean, file) && !rest.length, 'Unexpected mock argv');
    if (expected) {
      const output = result.stdout + result.stderr;
      required(output.includes('refusal=scan-findings field=body-file') && !output.includes(digits),
        'Missing or disclosed body refusal');
    }
  }
  s.observed.refusal = 'digit <stdin>:1, scan-findings field=body-file';
  s.effects.captured = ['issue', 'comment', '1', '--repo', repo, '--body-file', basename(clean)];
}

function checks(s) {
  const ratchet = join(s.repo, 'scripts', 'invariants-ratchet.json');
  s.effects.ratchetBefore = digest(ratchet);
  const base = run(s, s.tools.git, ['rev-parse', '--verify', 'origin/main^{commit}'], { cwd: s.repo, expected: null });
  const commands = [['check-invariants.py'], ['check-repo.py', '--eol-base', 'origin/main']];
  for (const [script, ...args] of commands) {
    const res = python(s, [script, ...args].join(' '), [join(s.repo, 'scripts', script), ...args],
      { cwd: s.repo, expected: null });
    s.observed[script] = { exit: res.status, findings: [...res.stdout.matchAll(/^([\w -]+ scan): (\d+) findings/gm)]
      .map(m => ({ check: m[1], count: Number(m[2]) })) };
  }
  tests(s, ['check_invariants', 'check_repo', 'scan_public']);
  s.effects.ratchetAfter = digest(ratchet);
  required(s.effects.ratchetBefore === s.effects.ratchetAfter, 'Ratchet changed');
  checkTests(s);
  required(s.observed['check-invariants.py'].exit === 0, 'Invariant findings');
  need(base.status === 0, 'Local origin/main missing');
  s.observed.base = base.stdout.trim();
  required(s.observed['check-repo.py'].exit === 0, 'Repository findings');
  need(s.health.gitleaks, 'Scanner cases skipped without Gitleaks');
}

const seed = `import json, os, sqlite3
c = sqlite3.connect('live/messages.db')
c.execute('PRAGMA journal_mode=WAL')
c.execute('PRAGMA wal_autocheckpoint=0')
c.execute('CREATE TABLE messages(message_hash, is_group, session_id, sequence, private_direction, timestamp, data)')
event = dict(sender=dict(user_id=42, nickname='MapleFixture', card='CardFixture'),
             group_name='ClubFixture', message='MapleFixture chose pears')
c.execute('INSERT INTO messages VALUES (71,1,23,1,-1,1000,?)', (json.dumps(event),))
c.commit()
os._exit(0)
`;

function sourceSnapshot(dir) {
  return { files: fs.readdirSync(dir).sort(), db: digest(join(dir, 'messages.db')),
    wal: digest(join(dir, 'messages.db-wal')) };
}

function data(s) {
  const root = mirror(s, false);
  const exporter = join(s.repo, 'scripts', 'snowluma_export.py');
  const stripper = join(s.repo, 'scripts', 'strip_history.py');
  const live = join(s.work, 'live');
  mkdir(live);
  python(s, 'seed committed WAL', ['-c', seed]);
  const before = sourceSnapshot(live);
  s.effects.sourceBefore = before;
  python(s, 'snapshot --live live/messages.db --copy copy.db',
    [exporter, 'snapshot', '--live', 'live/messages.db', '--copy', 'copy.db']);
  const copy = join(s.work, 'copy.db');
  const seal = json(copy + '.snapshot.json');
  required(seal.messages === 1 && seal.sha256 === digest(copy), 'Snapshot seal mismatch');
  python(s, 'export --db copy.db --out raw.jsonl --conv group:23',
    [exporter, 'export', '--db', 'copy.db', '--out', 'raw.jsonl', '--conv', 'group:23']);
  const raw = join(s.work, 'raw.jsonl');
  const row = json(raw);
  required(row.sender.nick === 'MapleFixture' && row.sender.card === 'CardFixture' && row.convName === 'ClubFixture' &&
    row.conv === 'group:23' && row.mid === '71' && row.segs[0].text.includes('MapleFixture'), 'Bad export');
  s.effects.rawBefore = digest(raw);
  tests(s, ['snowluma_export', 'strip_history'], root);
  checkTests(s);
  need(s.health.gitleaks, 'Gitleaks required for strip');
  python(s, 'init-key --key-file scratch.key', [stripper, 'init-key', '--key-file', 'scratch.key']);
  python(s, 'strip --key-file scratch.key --input raw.jsonl --out-dir out --name sample --gitleaks <scanner>',
    [stripper, 'strip', '--key-file', 'scratch.key', '--input', 'raw.jsonl', '--out-dir', 'out',
      '--name', 'sample', '--gitleaks', s.tools.scanner]);
  const body = join(s.work, 'out', 'sample.jsonl');
  const report = join(s.work, 'out', 'sample.report.json');
  const out = json(body);
  const summary = json(report);
  required(Object.keys(out).sort().join() === 'conv,dir,mid,segs,sender,src,time,v' &&
    /^P-[a-z]{8}$/.test(out.sender) && /^M-[a-z]{10}$/.test(out.mid) && /^group:G-[a-z]{8}$/.test(out.conv) &&
    out.segs.length === 1 && out.segs[0].text.includes('pears') &&
    !/MapleFixture|CardFixture|ClubFixture/.test(read(body) + read(report)) &&
    !/"(nick|card|convName|user_id|name)":/.test(read(body)) &&
    !/"(nick|card|convName|user_id)":/.test(read(report)),
    'Stripped schema or redaction mismatch');
  required(summary.schema === 'her.history-strip.v1' && summary.records_in === 1 && summary.records_out === 1 &&
    summary.replaced?.name >= 1 && summary.self_scan_findings === 0 &&
    summary.secret_scan === 'clean', 'Unexpected strip report');
  Object.assign(s.effects, { sourceAfter: sourceSnapshot(live), rawAfter: digest(raw), seal: seal.sha256,
    body: digest(body), report: digest(report) });
  required(JSON.stringify(before) === JSON.stringify(s.effects.sourceAfter) && digest(copy) === seal.sha256 &&
    s.effects.rawBefore === s.effects.rawAfter, 'Source changed');
  s.observed.records = summary.records_out;
  s.observed.forbiddenFields = 0;
}

function recall(s) {
  const names = fs.readdirSync(join(s.repo, 'scripts', 'tests')).filter(n => /^test_recall_[\w-]+\.py$/.test(n)).sort();
  need(names.length, 'No recall suites');
  tests(s, names.map(n => n.slice(5, -3)));
  s.observed.benchmark = { status: 'not-run' };
  checkTests(s);
  if (!s.tools.bench) {
    s.boundaries.push('Compiled memory-bench unavailable. Binary check not-run.');
    throw new Blocked('Provide --memory-bench at launch');
  }
  const question = 'Which orchard crate did we choose?';
  const answer = 'We chose the green orchard crate.';
  const corpus = [
    { question_id: 'orchard', question, answer, haystack_sessions: [[{ role: 'user', content: answer }]] },
    { question_id: 'orchard_abs', question, answer: 'Unknown',
      haystack_sessions: [[{ role: 'assistant', content: 'The observatory opens at dusk.' }]] },
  ];
  const input = JSON.stringify(corpus);
  s.effects.corpusSha256 = hash(input);
  s.observed.benchmark = { status: 'fail', executableSha256: digest(s.tools.bench) };
  const result = run(s, s.tools.bench, [], { action: 'memory-bench < synthetic JSON', input, cwd: s.work });
  const rows = result.stdout.trim().split(/\r?\n/).map(line => JSON.parse(line));
  required(rows.length === 2 && rows.every((row, i) => row.question_id === corpus[i].question_id &&
    row.autoeval_label.model === 'synthetic-exact' && row.autoeval_label.label === true &&
    row.hypothesis === (i ? '' : answer)), 'Incorrect answer or abstention');
  s.effects.jsonlSha256 = hash(result.stdout);
  Object.assign(s.observed.benchmark, { status: 'pass', exact: 1, abstained: 1 });
}

function release(s) {
  const script = join(s.repo, 'scripts', 'release.ps1');
  const lines = read(script).split(/\r?\n/);
  // Pin the control flow too. A changed line requires a new offline review before running the harness.
  const anchors = new Map([
    [74, 'function Get-GitHubReleaseState('], [81, '$raw = & gh release view '],
    [95, 'function Get-RepositoryData('], [96, '$raw = & gh api '],
    [201, 'function Invoke-Stage {'], [211, 'if (-not $DryRun) {'],
    [215, '$existing = Get-GitHubReleaseState $Tag'], [232, '}'],
    [240, 'Invoke-StageAttempt '], [249, 'function Invoke-StageAttempt('],
    [253, 'if ($RunId) {'], [254, '$runInfo = Get-RepositoryData "actions/runs/$RunId"'],
    [262, '& gh run download $RunId '], [269, '} else {'], [273, '$sourceDir = [IO.Path]::GetFullPath($ArtifactDir)'],
    [316, 'if ($DryRun) {'], [318, 'return'],
  ]);
  s.observed.sourceLines = [];
  for (const [n, prefix] of anchors) {
    required(lines[n - 1]?.trimStart().startsWith(prefix), 'Review release.ps1 line ' + n);
    s.observed.sourceLines.push(n);
  }
  const harness = read(join(s.repo, 'scripts', 'tests', 'release-boundary.ps1'));
  required(harness.includes('$env:PATH = $Root') && harness.includes('function gh {') &&
    harness.includes('function python {'), 'Release doubles missing');
  s.effects.releaseSourceSha256 = digest(script);
  s.observed.runIdDryRun = 'API lookup and conditional artifact download before return';
  s.observed.releaseView = 'non-dry stage only';
  tests(s, ['release_pipeline']);
  checkTests(s);
  s.observed.windowsHarness = win ? 'pass' : 'not-run';
}

function build(s) {
  const root = mirror(s, true);
  tests(s, [
    'cargo_slot:test_rejects_unsafe_ticket_names:test_crate_her_voice_start_banner_and_compact_tail',
    win ? 'codex_task:WinPs1UsageTests' : 'codex_task:ShReceipts',
    'merge_check', 'lockfile_exceptions',
    'ci_suite:KnownRedList:Classify:Shard:FailedTests:test_actual_checkout_recorded_before_and_after_the_suite',
    'affected_targets', 'run_scans', 'summarize_failed_run',
    'pre_push_hook:test_a_missing_scanner_is_its_own_refusal',
  ], root);
  checkTests(s);
  if (!win) s.boundaries.push('Windows cargo-slot cases skipped on this platform.');
  else {
    const slots = s.observed.tests.find(test => test.suite === 'test_cargo_slot.py');
    required(slots?.count === 2 && slots.skipped === 0 && slots.status === 'pass', 'Both Windows cargo-slot tests must pass');
  }
}

const features = {
  'public-guards-and-gh-wrapper': [guards, 'Clean body captured exactly once, digit finding refused before capture',
    'Capture-only gh. No remote API or protection checks.'],
  'repo-checks-and-invariants': [checks, 'Two clean scans and passing checker suites with a stable ratchet',
    'Current working files and local origin/main only.'],
  'offline-data-and-stripping': [data, 'One sealed export and redacted row, unchanged inputs and clean report',
    'Synthetic store only. SQLite shared memory is transient.'],
  'memory-bench-and-recall': [recall, 'Recall suites pass and compiled benchmark returns a hit and abstention',
    'Synthetic exact judge only. No dense calibration.'],
  'release-packaging-offline': [release, 'Pinned dry-run call sites and passing release suite',
    'Static boundary and test doubles only. No signing or publication.'],
  'build-slots-and-hooks': [build, 'Selected offline orchestration and hook tests pass',
    'Fake build and task commands. No hosted runner, push or live task.'],
};

function snapshot(s) {
  const refs = dir => hash(git(s, dir, 'for-each-ref', '--format=%(refname) %(objectname)'));
  return { repoHead: commit(s), repoRefs: refs(s.repo), fixtureRefs: refs(join(s.run, 'fixture')),
    mockCalls: read(plain(join(s.run, 'gh.jsonl'))).split(/\r?\n/).filter(Boolean).length };
}

function drive(s, feature) {
  required(Object.hasOwn(features, feature), 'Unknown feature');
  const [execute, expected, gap] = features[feature];
  const dest = plain(join(s.evidence, feature));
  fs.mkdirSync(dest);
  s.actions = [];
  s.observed = { tests: [] };
  s.effects = {};
  s.boundaries = [gap, 'Command capture and Git snapshots do not measure host network traffic.'];
  const proof = {
    runId: s.runId, commit: s.repoCommit, executableSha256: digest(fileURLToPath(import.meta.url)),
    platform: process.platform + '-' + process.arch, fixtureProfile: 'offline-tools',
    feature, action: 'drive --feature ' + feature, expected, observed: s.observed,
    independentSideEffects: s.effects, standInBoundaries: s.boundaries, status: 'not-run',
  };
  try {
    s.health = health(s);
    s.effects.before = snapshot(s);
    s.work = fs.mkdtempSync(join(s.run, 'case-'));
    execute(s);
    proof.status = 'pass';
  } catch (e) {
    proof.status = e instanceof Blocked ? 'blocked' : 'fail';
    s.observed.reason = reason(e);
  }
  if (s.effects.before) {
    try {
      const before = s.effects.before;
      const after = s.effects.after = snapshot(s);
      required(before.repoRefs === after.repoRefs && before.fixtureRefs === after.fixtureRefs, 'Git refs changed');
      required(after.mockCalls - before.mockCalls === (execute === guards && proof.status === 'pass' ? 1 : 0),
        'Unexpected gh call count');
    } catch (e) {
      proof.status = 'fail';
      s.effects.error = reason(e);
    }
  }
  write(join(dest, 'actions.jsonl'), s.actions.map(a => JSON.stringify(a) + '\n').join(''));
  write(join(dest, 'side-effects.json'), s.effects);
  write(join(dest, 'proof.json'), proof);
  console.log(JSON.stringify({ feature, status: proof.status, reason: s.observed.reason }));
  process.exitCode = { pass: 0, fail: 1, blocked: 2 }[proof.status];
}

function proofs(dir, root = dir, entries = {}) {
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    required(!entry.isSymbolicLink(), 'Redirected evidence');
    const file = join(dir, entry.name);
    if (entry.isDirectory()) proofs(file, root, entries);
    else if (entry.name === 'proof.json') entries[path.relative(root, file)] = digest(file);
  }
  return entries;
}

function checkRunContents(dir, runId, ownMarker = join(dir, marker)) {
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const name = win ? entry.name.toLowerCase() : entry.name;
    const file = join(dir, entry.name);
    required(name !== 'proof.json', 'Run contains proof evidence');
    if (markers.includes(name)) {
      required(same(file, ownMarker) && entry.isFile() && json(file).runId === runId, 'Foreign ownership marker');
    } else if (entry.isDirectory() && !entry.isSymbolicLink()) {
      checkRunContents(file, runId, ownMarker);
    }
  }
}

function cleanup(s) {
  const before = proofs(s.evidence);
  const report = { runId: s.runId, commit: s.repoCommit, proofs: before, status: 'fail' };
  try {
    // The exclusive command lock outlives every synchronous child, including on failed drives.
    const verified = owned(join(s.run, 'state.json'));
    const { started, reaped } = verified.children;
    report.children = { started, reaped };
    report.ownedChildrenRemaining = started - reaped;
    required(report.ownedChildrenRemaining === 0, 'Unreaped children');
    required(!s.uncertain && same(plain(s.run), fs.realpathSync.native(s.run)), 'Ambiguous run ownership');
    checkRunContents(s.run, s.runId);
    fs.rmSync(s.run, { recursive: true, maxRetries: 3 });
    report.runRemoved = !stat(s.run);
    const after = proofs(s.evidence);
    report.proofsPreserved = Object.entries(before).every(([file, sha]) => after[file] === sha);
    required(report.runRemoved && report.proofsPreserved, 'Teardown verification failed');
    report.status = 'pass';
  } finally {
    write(join(s.evidence, 'cleanup.json'), report);
    console.log(JSON.stringify(report));
  }
}

function main([command, ...argv]) {
  const options = {
    launch: ['run-dir', 'evidence-dir', 'repo-root', 'python', 'memory-bench', 'gitleaks'],
    doctor: ['state'], drive: ['state', 'feature'], cleanup: ['state'],
  };
  required(Object.hasOwn(options, command), 'Expected launch, doctor, drive or cleanup');
  const args = {};
  for (let i = 0; i < argv.length; i += 2) {
    const name = argv[i].slice(2);
    required(argv[i].startsWith('--') && options[command].includes(name) && !args[name] &&
      argv[i + 1] && !argv[i + 1].startsWith('--'), 'Invalid arguments');
    args[name] = argv[i + 1];
  }
  if (command === 'launch') return launch(args);
  const s = owned(args.state);
  locked(s, () => {
    if (command === 'cleanup') cleanup(s);
    else if (command === 'doctor') doctor(s);
    else drive(s, args.feature);
  }, command !== 'doctor');
}

function locked(s, operation, persist = true) {
  const lock = join(s.run, '.active');
  fs.writeFileSync(lock, s.runId, { flag: 'wx' });
  try {
    s.children = owned(join(s.run, 'state.json')).children;
    operation();
  } finally {
    if (!s.uncertain && stat(lock) && read(lock) === s.runId) {
      if (persist) write(join(s.run, 'children.json'), s.children);
      fs.unlinkSync(lock);
    }
  }
}

try {
  main(process.argv.slice(2));
} catch (e) {
  console.error(reason(e));
  process.exitCode = e instanceof Blocked ? 2 : 1;
}
