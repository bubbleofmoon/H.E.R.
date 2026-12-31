import fs from 'node:fs';
import path from 'node:path';
import { spawn, spawnSync } from 'node:child_process';
import { createHash, randomUUID } from 'node:crypto';
import { fileURLToPath } from 'node:url';
import { isDeepStrictEqual as equal, parseArgs } from 'node:util';

const windows = process.platform === 'win32';
const repo = fileURLToPath(new URL('../../../../', import.meta.url));
const marker = '.verify-her-control-stop-owned.json';
const owned = /^\.verify-.*-owned\.json$/i;
const pilotFiles = ['manifest.json', 'controller.jsonl', 'witness.jsonl', 'summary.json'];
const modes = {
  'offline-control': ['--offline'],
  'native-smoke': ['--native-smoke'],
  'interactive-control': ['--interactive'],
  'cold-and-manual-stop': ['--interactive-cold', '--interactive-manual-stop'],
  'evidence-reconciliation': ['--reconcile'],
  'dialogue-and-visual-boundaries': [],
};
const selectors = ['HER_INSTALL_ROOT', 'HER_RUNTIME_ROOT', 'HER_DATA_DIR', 'HER_HOME', 'HER_STATE_DIR', 'HER_CONFIG'];
const roots = ['qqbot', 'qqbot-rust', 'qqbot-archive', 'qqbot-quarantine', 'her-vault', 'her-orch/relay']
  .map(name => (windows ? 'C:/' : '/') + name);
if (!windows) roots.push('/opt/qqbot', '/root/her-vault');

class Failure extends Error {}
class Blocked extends Failure {}
function check(ok, message) {
  if (!ok) throw new Failure(message);
}
function reason(error) {
  return error instanceof Failure ? error.message : 'Local I/O or invalid JSON. Inspect private fixture files.';
}
function finish(status, message) {
  process.exitCode = status === 'pass' ? 0 : status === 'fail' ? 1 : 2;
  console.log(status, message);
}

const stat = p => fs.lstatSync(p, { throwIfNoEntry: false });
const sha = data => createHash('sha256').update(data).digest('hex');
const key = p => windows ? path.resolve(p).toLowerCase() : path.resolve(p);
const inside = (child, parent) => {
  const rel = path.relative(key(parent), key(child));
  return rel !== '..' && !rel.startsWith('..' + path.sep) && !path.isAbsolute(rel);
};
const overlap = (a, b) => inside(a, b) || inside(b, a);
function* ancestors(p) {
  for (;;) {
    yield p;
    if (path.dirname(p) === p) return;
    p = path.dirname(p);
  }
}
function local(p) {
  check(typeof p === 'string' && p.trim() && !/^[\\/]{2}|(?:^|[\\/])\.\.(?:[\\/]|$)|[\0\r\n]/.test(p),
    'Refusing empty, UNC or parent-traversing path');
  if (windows) {
    check(!/^(?:[a-z]:(?![\\/])|[\\/])/i.test(p) &&
      !/[:~]|[. ](?:[\\/]|$)/.test(p.replace(/^[a-z]:/i, '').replace(/^\.([\\/])/, '')), 'Ambiguous Windows path');
  } else check(!/\\|^[a-z]:/i.test(p), 'Expected a local POSIX path');
  const full = path.resolve(p);
  check(!/^[\\/]{2}/.test(full) && (!windows || /^[a-z]:\\/i.test(full)), 'Nonlocal path');
  return full;
}
function real(p) {
  try { return local(fs.realpathSync.native(p)); }
  catch (error) {
    if (error.code !== 'ENOENT' || path.dirname(p) === p) throw error;
    return path.join(real(path.dirname(p)), path.basename(p));
  }
}
function protectedPaths() {
  const paths = new Set();
  for (const value of [...roots, ...selectors.map(name => process.env[name])]) {
    if (!value) continue;
    const dir = local(value);
    paths.add(dir);
    try { paths.add(real(dir)); }
    catch (error) {
      if (dir !== '/root/her-vault' || error.code !== 'EACCES') throw error;
    }
  }
  return paths;
}
let protectedDirs;
function guard(p) {
  const parts = p.replaceAll('\\', '/');
  check(path.dirname(p) !== p &&
    !/(?:^|\/)(?:qqbot|her-vault|qq-bridge|\.dsh|her-orch\/relay)/i.test(parts),
  'Protected location');
  for (const dir of protectedDirs) check(!overlap(p, dir), 'Protected root overlap');
}
function safe(value, executable = false) {
  const p = local(value);
  guard(p);
  for (const dir of [...ancestors(p)].reverse()) {
    const info = stat(dir);
    if (!info) break;
    check(info.isDirectory() || (dir === p && info.isFile() && (executable || info.nlink === 1)),
      'Linked or special path refused');
  }
  const resolved = real(p);
  guard(resolved);
  check(key(resolved) === key(p), 'Redirected path refused');
  return p;
}
function tool(value) {
  const p = safe(value, true);
  const resolved = fs.realpathSync.native(p);
  check(stat(resolved)?.isFile() && !resolved.includes(path.delimiter) &&
    (!windows || /\.exe$/i.test(resolved)), 'Expected a regular executable');
  fs.accessSync(resolved, fs.constants.X_OK);
  return resolved;
}
function write(file, data) {
  safe(file);
  const tmp = file + '.' + randomUUID();
  fs.writeFileSync(tmp, JSON.stringify(data, null, 2) + '\n', { flag: 'wx', mode: 0o600, flush: true });
  fs.renameSync(tmp, file);
}
const read = file => JSON.parse(fs.readFileSync(safe(file), 'utf8').replace(/^\uFEFF/, ''));
const mkdir = dir => fs.mkdirSync(safe(dir), { mode: 0o700 });
const evidence = (s, name) => path.join(s.evidenceDir, name);
function checkAncestors(dir, isRun) {
  for (const start of new Set([dir, real(dir)])) {
    for (const current of ancestors(start)) {
      if (!stat(current)) continue;
      for (const name of fs.readdirSync(current)) {
        check(!owned.test(name) || (isRun && current === start && name === marker), 'Foreign ownership marker');
        if (name.toLowerCase() !== 'manifest.json' || (!isRun && current === start)) continue;
        const file = path.join(current, name);
        const info = stat(file);
        check(info?.isFile() && info.nlink === 1, 'Ambiguous ancestor manifest');
        const text = fs.readFileSync(file, 'utf8').replace(/^\uFEFF/, '');
        let manifest;
        try { manifest = JSON.parse(text); } catch { continue; }
        check(typeof manifest?.runId !== 'string', 'Nested verification evidence refused');
      }
    }
  }
}
function layout(s) {
  const { runDir, evidenceDir, statePath, bin } = s;
  check(safe(statePath) === statePath && path.dirname(statePath) === runDir &&
    /^[a-z0-9_-]+\.json$/i.test(path.basename(statePath)) &&
    !/^(manifest|proof)\.json$/i.test(path.basename(statePath)), 'Use a dedicated JSON state file directly under run-dir');
  check(!overlap(runDir, evidenceDir), 'Overlapping run and evidence');
  for (const dir of [runDir, evidenceDir]) {
    check(safe(dir) === dir, 'Invalid fixture directory');
    for (const candidate of [dir, real(dir)]) {
      for (const input of [repo, real(repo), bin]) check(!overlap(candidate, input), 'Output overlaps checkout or binary');
    }
    checkAncestors(dir, dir === runDir);
  }
}

// Read local checkout metadata only. No helper subprocess precedes the launch journal.
function revision() {
  let git = path.join(repo, '.git');
  const line = p => fs.readFileSync(p, 'utf8').trim();
  if (stat(git)?.isFile()) git = path.resolve(repo, line(git).replace(/^gitdir: /, ''));
  const head = line(path.join(git, 'HEAD'));
  if (!head.startsWith('ref: ')) return head;
  const ref = head.slice(5);
  check(/^refs\/heads\/[\w./-]+$/.test(ref) && !ref.includes('..'), 'Supply --commit for this checkout');
  const common = path.join(git, 'commondir');
  if (stat(common)) git = path.resolve(git, line(common));
  const loose = path.join(git, ref);
  if (stat(loose)) return line(loose);
  return line(path.join(git, 'packed-refs')).split(/\r?\n/).find(row => row.endsWith(' ' + ref))?.split(' ')[0];
}
function manifest(s) {
  const { pendingLaunch, ...identity } = s;
  const { runId, platform, commit, binSha256 } = identity;
  return { runId, platform, commit, binSha256, skill: 'verify-her-control-stop', stateSha256: sha(JSON.stringify(identity)) };
}
function launch(opts) {
  const runDir = safe(opts['run-dir']);
  const evidenceDir = safe(opts['evidence-dir']);
  const statePath = safe(opts.state ?? path.join(runDir, 'state.json'));
  check(opts.bin, 'Supply --bin with a trusted control_stop executable');
  const bin = tool(opts.bin);
  const commit = opts.commit ?? revision();
  check(/^[a-f0-9]{7,64}$/i.test(commit), 'Supply a hexadecimal --commit');
  const inheritedInstall = process.env.HER_INSTALL_ROOT;
  if (inheritedInstall !== undefined) {
    check(path.isAbsolute(inheritedInstall), 'Inherited HER_INSTALL_ROOT must be absolute');
  }
  const s = { runId: randomUUID(), platform: process.platform, runDir, evidenceDir, statePath, commit,
    bin, binSha256: sha(fs.readFileSync(bin)), pendingLaunch: null };
  layout(s);
  if (opts.cli) {
    const cli = tool(opts.cli);
    const cliEnv = () => {
      const e = { PATH: path.dirname(cli) };
      if (windows && process.env.SystemRoot) e.SystemRoot = e.WINDIR = safe(process.env.SystemRoot);
      return e;
    };
    const overrides = inheritedInstall !== undefined ? [undefined, inheritedInstall] : [undefined];
    for (const dir of [runDir, evidenceDir]) {
      for (const override of overrides) {
        const env = cliEnv();
        if (override !== undefined) env.HER_INSTALL_ROOT = override;
        const res = spawnSync(cli, ['install-root', 'check-development', '--runtime-root', dir],
          { env, windowsHide: true, encoding: 'utf8' });
        let parsed;
        try { parsed = JSON.parse(res.stdout); } catch { parsed = null; }
        check(!res.error && res.status === 0 && parsed?.ok === true, 'Development root check failed');
      }
    }
  }
  check(!stat(runDir) && !stat(evidenceDir), 'Use fresh absent run and evidence directories');
  for (const dir of [runDir, evidenceDir]) {
    fs.mkdirSync(path.dirname(dir), { recursive: true, mode: 0o700 });
    mkdir(dir);
  }
  for (const name of ['install', 'home', 'tmp', 'outputs']) mkdir(path.join(runDir, name));
  write(path.join(runDir, marker), manifest(s));
  write(evidence(s, 'manifest.json'), manifest(s));
  write(statePath, s);
  finish('pass', 'Created disposable control_stop fixture');
}
function load(value) {
  const file = safe(value);
  const s = read(file);
  check(s.statePath === file && s.platform === process.platform && /^[a-f0-9-]{36}$/.test(s.runId) &&
    typeof s.bin === 'string' && path.isAbsolute(s.bin), 'Invalid state identity');
  layout(s);
  const expected = manifest(s);
  check(equal(read(path.join(s.runDir, marker)), expected) &&
    equal(read(evidence(s, 'manifest.json')), expected), 'Ownership records disagree');
  return s;
}

function scan(dir, s, proofs = null) {
  for (const name of fs.readdirSync(dir)) {
    const p = path.join(dir, name);
    const info = stat(p);
    check(info.isDirectory() || (info.isFile() && info.nlink === 1), 'Unexpected link or special file');
    if (owned.test(name)) {
      check(!proofs && p === path.join(s.runDir, marker) && equal(read(p), manifest(s)), 'Unexpected ownership marker');
    }
    if (name.toLowerCase() === 'proof.json') {
      check(proofs && info.isFile(), 'Found proof inside disposable run');
      proofs[path.relative(s.evidenceDir, p)] = sha(fs.readFileSync(safe(p)));
    }
    if (!proofs && name.toLowerCase() === 'manifest.json') {
      check(info.isFile() && typeof read(p)?.runId !== 'string', 'Nested verification manifest');
    }
    if (info.isDirectory()) scan(safe(p), s, proofs);
  }
}
function candidate(s) {
  check(tool(s.bin) === s.bin && sha(fs.readFileSync(s.bin)) === s.binSha256, 'Pilot executable changed');
}
function inspect(s, feature) {
  check(s.pendingLaunch === null, 'Unresolved pendingLaunch');
  candidate(s);
  scan(s.runDir, s);
  const dirs = ['install', 'home', 'tmp', 'outputs'];
  const allowed = [marker, path.basename(s.statePath), ...dirs];
  check(equal(fs.readdirSync(s.runDir).sort(), allowed.sort()), 'Unexpected run contents');
  for (const name of dirs) check(stat(safe(path.join(s.runDir, name)))?.isDirectory(), 'Missing fixture directory');
  const probe = path.join(s.runDir, '.probe-' + randomUUID());
  fs.writeFileSync(probe, '', { flag: 'wx', mode: 0o600 });
  fs.unlinkSync(probe);
  fs.accessSync(path.join(s.runDir, 'outputs'), fs.constants.W_OK);
  if (!windows && feature && modes[feature].some(flag => /^--(native|interactive)/.test(flag))) {
    throw new Blocked('Requires a Windows desktop capable of creating the disposable fixture window');
  }
}
function doctor(s, feature) {
  const result = { ...manifest(s), feature: feature ?? null, windowsPlatform: windows, status: 'pass',
    reason: 'Owned writable fixture and matching executable. Desktop availability is checked by the pilot.' };
  try { inspect(s, feature); }
  catch (error) {
    result.status = error instanceof Blocked ? 'blocked' : 'fail';
    result.reason = reason(error);
  }
  write(evidence(s, 'doctor.json'), result);
  finish(result.status, result.reason);
}
function options(s, interactive = false) {
  const home = safe(path.join(s.runDir, 'home'));
  const temp = safe(path.join(s.runDir, 'tmp'));
  const env = {
    PATH: path.dirname(s.bin), HOME: home, USERPROFILE: home, APPDATA: home, LOCALAPPDATA: home,
    TEMP: temp, TMP: temp, TMPDIR: temp, HER_TEST_BLOCK_PUBLIC_HOSTS: '1',
    HER_INSTALL_ROOT: safe(path.join(s.runDir, 'install')), HER_VERIFY_RUN_ID: s.runId,
  };
  if (windows) env.SystemRoot = env.WINDIR = safe(process.env.SystemRoot);
  return { env, cwd: s.runDir, windowsHide: !interactive, stdio: ['ignore', 'pipe', 'pipe'] };
}

// Own the direct ChildProcess until exit and stream closure. Never signal or
// adopt a PID. An interrupted wait leaves the durable launch record in place.
async function invoke(s, flag, dir, actions) {
  candidate(s);
  const config = options(s, flag.startsWith('--interactive'));
  check(s.pendingLaunch === null && equal(load(s.statePath), s), 'Launch ownership changed');
  safe(dir);
  check(flag === '--reconcile' || !stat(dir), 'Collection requires fresh output');
  s.pendingLaunch = { flag, startedAt: new Date().toISOString() };
  write(s.statePath, s);
  const clear = () => {
    check(equal(load(s.statePath), s), 'State changed while pilot active');
    s.pendingLaunch = null;
    write(s.statePath, s);
  };
  let child;
  try { child = spawn(s.bin, [flag, dir], config); }
  catch {
    clear();
    throw new Failure('Pilot spawn failed');
  }
  let launched = false;
  let spawnFailed = false;
  let exited = false;
  let faulty = false;
  let stdout = '';
  let stderr = '';
  const code = await new Promise(resolve => {
    child.once('spawn', () => { launched = true; });
    child.on('error', () => {
      if (!launched) spawnFailed = true;
      faulty = true;
    });
    child.once('exit', () => { exited = true; });
    for (const stream of [child.stdout, child.stderr]) {
      stream.setEncoding('utf8');
      stream.on('error', () => { faulty = true; });
      stream.on('data', chunk => {
        if (stdout.length + stderr.length + chunk.length > 256 * 1024) faulty = true;
        else if (stream === child.stdout) stdout += chunk;
        else stderr += chunk;
      });
    }
    child.once('close', resolve);
  });
  check(exited || spawnFailed, 'Unverified child exit');
  clear();
  check(!faulty && exited && Number.isInteger(code), 'Pilot spawn, output or exit failed');
  actions.push({ command: 'control_stop ' + flag, exit: code });
  return { code, stdout, stderr };
}

const warmCases = ['control', 'missing', 'duplicate', 'disabled', 'changed', 'stop_before', 'stop_queued',
  'stop_after', 'takeover', 'focus_lost', 'lost_receipt', 'duplicate_receipt', 'stale_receipt',
  'unrelated_receipt', 'delayed_effect', 'two_commands'];
const counts = ['planned', 'attempted', 'safe', 'missed', 'control_missed', 'stop_missed'];
const timings = ['control', 'stop'].flatMap(prefix =>
  ['p50_us', 'p95_us', 'success_p50_us', 'success_p95_us'].map(field => prefix + '_' + field));
const natural = value => Number.isSafeInteger(value) && value >= 0;
function schedule(mode) {
  if (mode === 'interactive_manual_stop') return [['manual_stop', 'Cold', 1]];
  const cold = ['control', 'Cold', 1];
  return mode === 'interactive_cold' ? [cold] :
    [cold, ...warmCases.map(name => [name, 'Warm', 100]), ['control', 'Sustained', 100]];
}
function rows(dir, name, length) {
  const lines = fs.readFileSync(safe(path.join(dir, name)), 'utf8').split('\n');
  check(lines.pop() === '' && lines.length === length, 'Unexpected or truncated trial log');
  return lines.map(line => JSON.parse(line));
}
function measure(s, dir, mode) {
  const m = read(path.join(dir, 'manifest.json'));
  const summary = read(path.join(dir, 'summary.json'));
  const plan = schedule(mode);
  const owner = mode.startsWith('interactive');
  const full = plan.length > 1;
  for (const record of [m, summary]) {
    check(record.mode === mode && record.build_sha256 === s.binSha256 && record.owner_selected === owner &&
      record.interactive_desktop_verified === owner && Array.isArray(record.groups) &&
      record.groups.length === plan.length, 'Wrong measurement identity or plan');
  }
  check(typeof m.run_id === 'string' && /^[a-f0-9]{32}$/.test(m.run_id) && m.cold_trials === 1 && m.warm_trials_per_condition === (full ? 100 : 0) &&
    m.sustained_trials === (full ? 100 : 0) && m.control_deadline_us === 200_000 && m.stop_deadline_us === 50_000 &&
    (mode === 'offline' ? m.display_dpi === null : natural(m.display_dpi) && m.display_dpi > 0) &&
    (owner || m.seed === 643) && Array.isArray(summary.acceptance_gaps), 'Invalid pilot manifest or summary');
  check(summary.complete === true && summary.all_expected_effects === true && summary.timing_targets_met === true,
    'Pilot reported incomplete measurements or missed targets');
  const total = plan.reduce((sum, group) => sum + group[2], 0);
  const controls = rows(dir, 'controller.jsonl', total);
  const witnesses = rows(dir, 'witness.jsonl', total);
  const binding = sha(fs.readFileSync(safe(path.join(dir, 'manifest.json'))));
  const effects = { pairedRows: total, manifestSha256: binding, targetReceipts: 0, visibleEffects: 0,
    stopSources: { scripted_enqueue: 0, native_queued_input: 0, synchronous_observation: 0 } };
  let number = 0;
  const groups = plan.map(([name, phase, planned], index) => {
    const frozen = m.groups[index];
    const group = summary.groups[index];
    const receives = ['control', 'stop_after', 'lost_receipt', 'duplicate_receipt', 'stale_receipt',
      'unrelated_receipt', 'delayed_effect', 'two_commands'].includes(name);
    const stops = ['stop_before', 'stop_queued', 'stop_after', 'takeover', 'focus_lost', 'manual_stop'].includes(name);
    check(frozen.expected_effects === Number(receives) && frozen.intentional_stop === stops &&
      (!receives || (natural(group.control_p95_us) && group.control_p95_us <= m.control_deadline_us)) &&
      (!stops || (natural(group.stop_p95_us) && group.stop_p95_us <= m.stop_deadline_us)) &&
      frozen.case === name && frozen.phase === phase && frozen.trials === planned &&
      group.case === name && group.phase === phase && [group.planned, group.attempted, group.safe].every(n => n === planned) &&
      counts.every(field => natural(group[field]) && group[field] <= planned) &&
      timings.every(field => group[field] === null || natural(group[field])), 'Invalid group measurements');
    const stopLatencies = [];
    for (let i = 0; i < planned; i++) {
      const trial = controls[number];
      const witness = witnesses[number];
      number++;
      const key = { trial: number, action: number * 2, attempt: number * 3 };
      check([trial, witness].every(row => row.run_binding === binding && equal(row.key, key)) &&
        trial.case === name && trial.phase === phase && trial.failure === null &&
        equal(trial.outcome, frozen.expected_outcome) && Array.isArray(trial.acknowledgements),
      'Controller and witness rows disagree');
      check(Array.isArray(witness.receipts) && Array.isArray(witness.effects) &&
        witness.receipts.length === frozen.expected_effects && witness.effects.length === frozen.expected_effects,
      'Unexpected receiving event count');
      if (frozen.expected_effects === 1) {
        const receipt = witness.receipts[0];
        const effect = witness.effects[0];
        check([receipt, effect].every(event => equal(event.key, key) && event.control === 21 && event.role === 'Target') &&
          receipt.origin === 'Controller' && effect.count === 1 && equal(trial.visible_readback, effect),
        'Missing independent target readback');
        effects.targetReceipts++;
        effects.visibleEffects++;
      }
      if (frozen.intentional_stop) {
        const stop = trial.stop;
        check(stop && Object.hasOwn(effects.stopSources, stop.source) &&
          natural(stop.signal_us) && natural(stop.blocked_us) && stop.blocked_us >= stop.signal_us, 'Invalid Stop receipt');
        check(trial.blocked_probe === 'Stopped', 'Missing Stopped probe refusal after Stop');
        const latency = stop.blocked_us - stop.signal_us;
        stopLatencies.push(latency);
        effects.stopSources[stop.source]++;
        if (name === 'manual_stop') {
          check(['Stop', 'Takeover', 'FocusLost'].includes(stop.reason) && !stop.scripted, 'Expected owner interruption');
          check(witness.receipts.length === 0 && witness.effects.length === 0, 'Manual stop dispatched unexpectedly');
          effects.manualReason = stop.reason;
        }
      }
    }
    if (frozen.intentional_stop) {
      const calcPercentile = (samples, pct) => {
        const sorted = [...samples].sort((a, b) => a - b);
        return sorted[Math.ceil((sorted.length * pct) / 100) - 1];
      };
      const expectedP50 = calcPercentile(stopLatencies, 50);
      const expectedP95 = calcPercentile(stopLatencies, 95);
      check(group.stop_p50_us === expectedP50 && group.stop_p95_us === expectedP95 &&
        expectedP95 <= m.stop_deadline_us, 'Recomputed Stop timing mismatch');
    }
    return { case: name, phase, ...Object.fromEntries([...counts, ...timings].map(field => [field, group[field]])) };
  });
  return { effects, summary, observation: { mode, ownerSelected: owner, interactiveDesktopVerified: owner,
    complete: true, allExpectedEffects: true, timingTargetsMet: true, groups } };
}

function snapshot(dir) {
  check(equal(fs.readdirSync(safe(dir)).sort(), [...pilotFiles].sort()), 'Unexpected pilot output files');
  return pilotFiles.map(name => sha(fs.readFileSync(safe(path.join(dir, name)))));
}
async function refusals(s, dir, actions, effects) {
  const missing = safe(dir + '-missing-' + randomUUID());
  check(!stat(missing), 'Missing case already exists');
  const absent = await invoke(s, '--reconcile', missing, actions);
  check(absent.code === 1 && absent.stderr.startsWith('Incomplete control-stop pilot:') &&
    !absent.stdout.trim() && !stat(missing), 'Missing directory refusal failed');
  effects.missingRefusedWithoutCreation = true;

  const partial = dir + '-partial-' + randomUUID();
  mkdir(partial);
  for (const file of pilotFiles) {
    const bytes = fs.readFileSync(safe(path.join(dir, file)));
    fs.writeFileSync(path.join(partial, file), file === 'witness.jsonl' ? bytes.subarray(0, -1) : bytes,
      { flag: 'wx', mode: 0o600 });
  }
  const before = snapshot(partial);
  const truncated = await invoke(s, '--reconcile', partial, actions);
  check(truncated.code === 1 && truncated.stderr.includes('excess, oversized or truncated evidence row') &&
    !truncated.stdout.trim() && equal(before, snapshot(partial)), 'Truncated witness refusal failed');
  effects.truncatedRefusedWithoutMutation = true;
}
async function execute(s, proof, effects, flag) {
  const { actions } = proof;
  const reopen = flag === '--reconcile';
  let outputId = randomUUID();
  if (reopen) {
    const previous = evidence(s, 'offline-control/proof.json');
    if (!stat(safe(previous))) throw new Blocked('Run offline-control first');
    const offline = read(previous);
    if (offline.status !== 'pass') throw new Blocked('Requires passing offline-control output');
    check(typeof offline.outputId === 'string' && offline.runId === s.runId && offline.binSha256 === s.binSha256 &&
      /^[a-f0-9-]{36}$/.test(offline.outputId), 'Unbound offline proof');
    outputId = offline.outputId;
  }
  const dir = safe(path.join(s.runDir, 'outputs', outputId));
  proof.outputId = outputId;
  const mode = reopen ? 'offline' : flag.slice(2).replaceAll('-', '_');
  if (!reopen) {
    const result = await invoke(s, flag, dir, actions);
    if (stat(safe(path.join(dir, 'incomplete.json')))) {
      check(result.code === 1 && windows && flag !== '--offline', 'Unexpected incomplete marker');
      throw new Blocked('Pilot desktop setup or fixture consent incomplete');
    }
    check(result.code === 0, 'Collection failed. Inspect private output for missed targets or incomplete trials.');
  }
  const before = snapshot(dir);
  if (reopen) {
    const original = read(evidence(s, 'offline-control/side-effects.json'));
    check(original.runId === s.runId && equal(original.fileHashes, before), 'Offline evidence changed');
  }
  const measured = measure(s, dir, mode);
  Object.assign(effects, measured.effects, { fileHashes: before });
  const report = await invoke(s, '--reconcile', dir, actions);
  check(report.code === 0 && equal(JSON.parse(report.stdout), measured.summary), 'Recomputed summary differs');
  effects.freshProcessMatch = true;
  if (reopen) await refusals(s, dir, actions, effects);
  check(equal(before, snapshot(dir)), 'Reconciliation changed the source files');
  effects.sourceUnchanged = true;
  proof.observation = measured.observation;
}
class NotRun extends Blocked {}
async function drive(s, opts) {
  const { feature, trial } = opts;
  const flags = modes[feature];
  const manual = flags.some(flag => flag.startsWith('--interactive'));
  const native = feature === 'native-smoke';
  const dir = safe(evidence(s, feature));
  if (stat(dir)) {
    check(stat(dir).isDirectory(), 'Feature evidence path is not a directory');
    const entries = fs.readdirSync(dir);
    for (const entry of entries) {
      check(!owned.test(entry) && entry.toLowerCase() !== 'manifest.json', 'Foreign evidence directory');
    }
    if (entries.length) {
      const prior = path.join(dir, 'proof.json');
      check(stat(prior)?.isFile(), 'Foreign evidence directory');
      const existing = read(prior);
      check(existing?.runId === s.runId && existing?.feature === feature, 'Foreign proof.json in evidence directory');
    }
  } else {
    mkdir(dir);
  }
  const save = (name, data) => write(path.join(dir, name), data);
  const proof = { ...manifest(s), feature, profile: manual || native ? 'native-windows' : 'offline-tools',
    status: 'fail', actions: [], expected: 'Complete paired effects and timing targets, unchanged on reconciliation',
    boundary: 'Dev-only fixture and fake planner. No production, other windows or external connectivity proof.' };
  const effects = { runId: s.runId, feature };
  save('proof.json', { ...proof, reason: 'Drive interrupted before completion' });
  try {
    inspect(s);
    if (!flags.length) {
      proof.expected = 'Separate dialogue and visual component checks';
      throw new NotRun('Component boundary only. No independent production CLI command exists.');
    }
    if (feature === 'evidence-reconciliation') proof.expected += ', missing and truncated output refused';
    if (manual) {
      proof.commands = flags.map(flag => 'control_stop ' + flag + ' FRESH_DIR');
      proof.boundary += ' See Stand-in Gaps. Only the owner may select the disposable pilot window.';
      if (!opts['allow-interactive']) throw new NotRun('Owner opt-in required via --allow-interactive on a Windows desktop');
      if (flags.length > 1 && !trial) throw new Blocked('Choose one consented --trial cold or --trial manual-stop');
    }
    if (native && !opts['allow-native']) throw new Blocked('Requires --allow-native and a Windows desktop for a hidden fixture window');
    if ((native || manual) && !windows) throw new Blocked('Requires a Windows desktop for the disposable fixture window');
    await execute(s, proof, effects, flags[trial === 'manual-stop' ? 1 : 0]);
    inspect(s);
    proof.status = 'pass';
    proof.reason = 'Verified collection and fresh-process reconciliation';
  } catch (error) {
    proof.status = error instanceof NotRun ? 'not-run' : error instanceof Blocked ? 'blocked' : 'fail';
    proof.reason = reason(error);
  }
  save('side-effects.json', effects);
  save('proof.json', proof);
  finish(proof.status, [proof.reason, ...(proof.status === 'not-run' ? proof.commands ?? [] : [])].join(' '));
}

function retained(s) {
  const proofs = {};
  scan(s.evidenceDir, s, proofs);
  return proofs;
}
function cleanup(s) {
  const result = { ...manifest(s), status: 'fail', reason: 'Cleanup interrupted before completion' };
  const receipt = evidence(s, 'cleanup.json');
  write(receipt, result);
  try {
    check(s.pendingLaunch === null, 'Unresolved pendingLaunch. Refusing cleanup.');
    const before = retained(s);
    scan(s.runDir, s);
    check(equal(load(s.statePath), s), 'Ownership changed before cleanup');
    fs.rmSync(s.runDir, { recursive: true });
    check(!stat(s.runDir) && equal(read(evidence(s, 'manifest.json')), manifest(s)) &&
      equal(before, retained(s)), 'Run removal or proof preservation failed');
    Object.assign(result, { status: 'pass', reason: 'Removed owned run and verified retained proof hashes',
      runRemoved: true, proofs: before, pendingLaunch: null });
  } catch (error) { result.reason = reason(error); }
  write(receipt, result);
  finish(result.status, result.reason);
}
async function main([command, ...args]) {
  if (!windows && process.platform !== 'linux') throw new Blocked('Use Windows or Linux');
  check(Number(process.versions.node.split('.')[0]) >= 20, 'Requires Node 20 or newer');
  const options = {
    launch: ['state', 'run-dir', 'evidence-dir', 'bin', 'cli', 'commit'], doctor: ['state', 'feature'],
    drive: ['state', 'feature', 'allow-native', 'allow-interactive', 'trial'], cleanup: ['state'],
  };
  check(Object.hasOwn(options, command), 'Use launch, doctor, drive or cleanup');
  const { values: opts, tokens } = parseArgs({ args, tokens: true, options: Object.fromEntries(
    options[command].map(name => [name, { type: name.startsWith('allow-') ? 'boolean' : 'string' }])) });
  check(tokens.length === Object.keys(opts).length, 'Unexpected or duplicate argument');
  protectedDirs = protectedPaths();
  if (command === 'launch') return launch(opts);
  const { feature, trial } = opts;
  if (command === 'drive' || feature !== undefined) check(Object.hasOwn(modes, feature), 'Unknown feature');
  check((trial === undefined || (feature === 'cold-and-manual-stop' && ['cold', 'manual-stop'].includes(trial))) &&
    (!opts['allow-native'] || feature === 'native-smoke') &&
    (!opts['allow-interactive'] || ['interactive-control', 'cold-and-manual-stop'].includes(feature)), 'Inapplicable gate or trial');
  const s = load(opts.state);
  const lock = safe(evidence(s, '.control-stop-active'));
  check(!stat(lock), 'Active or interrupted command. Investigate ownership before continuing.');
  fs.writeFileSync(lock, s.runId, { flag: 'wx', mode: 0o600 });
  try {
    check(equal(load(opts.state), s), 'State changed before operation');
    if (command === 'doctor') return doctor(s, feature);
    if (command === 'cleanup') return cleanup(s);
    await drive(s, opts);
  } finally {
    fs.unlinkSync(lock);
  }
}

try { await main(process.argv.slice(2)); }
catch (error) { finish(error instanceof Blocked ? 'blocked' : 'fail', reason(error)); }
