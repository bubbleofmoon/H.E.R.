#!/usr/bin/env node
import fs from 'node:fs';
import path from 'node:path';
import { inflateRawSync } from 'node:zlib';
import { spawnSync } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { setTimeout as delay } from 'node:timers/promises';
import { inventory, reconcile } from './reconcile-inventory.mjs';
import {
  actions, api, blocked, check, cleanup, cli, doctor, env, evidence, file, hash,
  launch, loadState, plain, primary, pythons, read, request, secret, settings, start, stop, target, withPeer,
} from './runtime.mjs';

async function query(s, db, sql, params, filename = file(s, 'data/' + db + '.db')) {
  check(fs.lstatSync(filename).isFile(), 'Missing SQLite database ' + db);
  const sqlite = await import('node:sqlite').catch(() => null);
  if (sqlite?.DatabaseSync) {
    const conn = new sqlite.DatabaseSync(filename, { readOnly: true });
    try {
      conn.exec('PRAGMA busy_timeout = 3000');
      return conn.prepare(sql).all(...params);
    } finally { conn.close(); }
  }
  const script = `import json, pathlib, sqlite3, sys
filename, sql, params = json.load(sys.stdin)
db = sqlite3.connect(pathlib.Path(filename).as_uri() + "?mode=ro", uri=True)
db.row_factory = sqlite3.Row
print(json.dumps([dict(row) for row in db.execute(sql, params)]))`;
  for (const python of pythons) {
    const options = { env: env(s), windowsHide: true, encoding: 'utf8', timeout: 10000 };
    if (spawnSync(python, ['-I', '-c', 'import sqlite3'], options).status !== 0) continue;
    const result = spawnSync(python, ['-I', '-c', script], { ...options, input: JSON.stringify([filename, sql, params]) });
    check(result.status === 0, 'SQLite read failed for ' + db);
    return JSON.parse(result.stdout);
  }
  blocked('Requires node:sqlite DatabaseSync or Python 3 with sqlite3');
}

const modeFile = s => read(file(s, 'data/mode.json')).mode;
const social = (s, key) => read(file(s, 'data/social-v2.json')).conversations[key].agentToken;
async function mode(s, expected) {
  const status = await api(s, '/api/status');
  const disk = modeFile(s);
  check(status.mode === expected && disk === expected && status.ownerQQ === s.ownerQQ, 'Mode or owner mismatch');
  return { mode: status.mode, disk, ownerQQ: status.ownerQQ };
}
async function changeMode(s, next) {
  const reply = await api(s, '/api/mode', { mode: next });
  check(reply.ok && reply.mode === next, 'Mode change failed');
  return mode(s, next);
}

async function driveMode(s, p) {
  p.before = await mode(s, 'mimic');
  const prior = social(s, primary);
  check(prior, 'Missing primary conversation credential');
  try {
    p.observed.switched = await changeMode(s, 'chatonly');
    const next = social(s, primary);
    p.independentSideEffects.generationChanged = Boolean(next && next !== prior);
    check(p.independentSideEffects.generationChanged, 'Mode change retained conversation credential');
  } finally {
    p.after = await changeMode(s, 'mimic');
  }
}

async function driveAuth(s, p) {
  const status = '/api/status';
  const auth = '/api/auth/status';
  const denied = async options => api(s, status, undefined, { ...options, status: 401 });
  await denied({ token: null });
  await denied({ token: secret() });
  p.before = { kind: (await api(s, auth)).authKind };
  check(p.before.kind === 'machine', 'Machine authority missing');
  await api(s, status);
  const first = await request(s, '/api/auth/first-run', { consoleToken: s.consoleToken, password: secret() },
    { token: null, browser: true });
  check(first.value.authenticated && first.cookie?.startsWith('her_browser_' + s.port + '_') &&
    first.cookie.includes('HttpOnly') && first.cookie.includes('SameSite=Strict'), 'Missing browser cookie policy');
  const cookie = first.cookie.split(';')[0];
  const browser = { token: null, cookie };
  check((await api(s, auth, undefined, browser)).authKind === 'browser', 'Browser authority missing');
  await api(s, status, undefined, browser);
  await denied({ cookie, token: secret() });
  p.observed.cookieAccepted = true;
  const token = secret();
  const rotated = await api(s, '/api/console/token', { token });
  check(rotated.ok && rotated.token === token && !rotated.generated, 'Manual rotation failed');
  await denied({ token: s.consoleToken });
  await denied(browser);
  await api(s, status, undefined, { token });
  check(read(file(s, 'config/config.json')).consoleToken === token &&
    fs.readFileSync(file(s, 'data/console-token'), 'utf8').trim() === token, 'Rotation not durable');
  p.after = { oldHeaderRejected: true, oldCookieRejected: true, newHeaderAccepted: true };
  p.independentSideEffects.rotationPublishedToBothFiles = true;
}

async function scope(s, expected) {
  const rows = await settings(s);
  const status = await api(s, '/api/status');
  const allow = rows.get('allow.groups').value.map(String).includes('4202');
  const rollout = rows.get('rollout.rustGroups').value.includes(target);
  const effective = status.allowGroups.includes('4202');
  check(allow === expected && rollout === expected && effective === expected, 'Conversation scope mismatch');
  return { allow, rollout, effective };
}
async function driveScope(s, p) {
  const change = action => api(s, '/api/conversations/scope', { conversation: target, action, confirm: true });
  p.before = await scope(s, false);
  const admitted = await change('admit');
  let token;
  try {
    check(admitted.ok && admitted.conversation === target && admitted.changed.includes('rollout.rustGroups'),
      'Admission receipt mismatch');
    p.observed.admitted = await scope(s, true);
    token = social(s, target);
    check(token && (await api(s, '/api/authorize/read', { key: target, token })).key === target,
      'Admitted conversation cannot read');
  } finally {
    const removed = await change('remove');
    check(removed.ok && removed.revoked.includes(target), 'Missing revocation receipt');
  }
  p.after = await scope(s, false);
  await api(s, '/api/authorize/read', { key: target, token }, { status: 403 });
  const current = social(s, target);
  check(current && token !== current, 'Revoked generation still present');
  p.independentSideEffects.socialCredentialRotated = true;
}

const setting = 'reply.wakeQuietMs';
async function timing(s) {
  const config = read(file(s, 'config/config.json'));
  const row = (await settings(s)).get(setting);
  const [stored] = await query(s, 'settings', 'SELECT value FROM settings WHERE key=?', [setting]);
  check(config.settingsStoreRequired && config.socialV2?.reply?.wakeQuietMs === undefined &&
    Number.isInteger(row.value) && row.value === JSON.parse(stored.value), 'Settings file/store disagreement');
  return { value: row.value, editRevision: row.editRevision, configBinding: config.settingsStoreRequired };
}
async function mutate(s, before) {
  const value = before.value + 1;
  const updated = await api(s, '/api/settings/set', { setting, value, expectedRevision: before.editRevision });
  check(updated.ok && updated.changed && updated.value === value, 'Timing write failed');
  const changed = await timing(s);
  check(changed.value === value && changed.configBinding === before.configBinding, 'Timing did not persist');
  return changed;
}
async function driveSettings(s, p) {
  const history = async () => (await api(s, '/api/settings/history?setting=' + setting)).entries;
  p.before = await timing(s);
  const prior = (await history())[0]?.entry ?? 0;
  const recent = async () => (await api(s, '/api/audit/recent?limit=500')).entries;
  const seen = new Set((await recent()).map(row => row.id));
  const checkAudit = async route => {
    const rows = await recent();
    const row = rows.find(item => typeof item.id === 'string' && item.id && !seen.has(item.id) &&
      item.path === route && item.method === 'POST' && item.ok === true && item.status === 200);
    check(row, 'Missing fresh console audit for ' + route);
    (p.observed.audit ??= []).push({ path: route, id: row.id, status: row.status });
    for (const item of rows) seen.add(item.id);
  };
  p.observed.changed = await mutate(s, p.before);
  const [entry] = await history();
  check(entry.entry > prior && entry.setting === setting && entry.old === p.before.value &&
    entry.new === p.observed.changed.value && entry.scope === 'global', 'Missing settings audit change');
  p.observed.entry = entry.entry;
  await checkAudit('/api/settings/set');
  const undone = await api(s, '/api/settings/undo', { entry: entry.entry });
  check(undone.ok && undone.setting === setting && undone.entry === entry.entry, 'Wrong undo receipt');
  p.after = await timing(s);
  const [last] = await history();
  check(last.entry > entry.entry && last.new === p.before.value && p.after.value === p.before.value &&
    p.after.configBinding === p.before.configBinding, 'Undo not durable');
  p.independentSideEffects.settingsDb = [p.before.value, p.observed.changed.value, p.after.value];
  p.independentSideEffects.undoEntry = last.entry;
  await checkAudit('/api/settings/undo');
}

async function driveTurns(s, p) {
  const id = name => s.runId + '-' + name;
  const resolve = (name, action, confirm, status = 200) =>
    api(s, '/api/turns/resolve', { turnId: id(name), action, confirm }, { status });
  const db = () => query(s, 'conversations',
    'SELECT id, state, pause_reason, resolution, resolution_by, ended_at FROM turn_ledger_turns WHERE id IN (?,?) ORDER BY id',
    [id('abandon'), id('retry')]);
  const initial = await api(s, '/api/turns');
  check(initial.pausedCount === 3 && initial.paused.some(row => row.turnId === id('bootstrap')), 'Missing seed turns');
  // First writer migrates the legacy rows. Both subjects must already be paused in SQLite before driving them.
  await resolve('bootstrap', 'retry', true);
  const snapshot = await api(s, '/api/turns');
  p.before = await db();
  check(snapshot.pausedCount === 2 && snapshot.paused.length === 2 && p.before.length === 2, 'Pause count mismatch');
  p.observed.codes = {};
  for (const name of ['abandon', 'retry']) {
    const row = snapshot.paused.find(t => t.turnId === id(name));
    check(row && row.code === hash(row.turnId).slice(0, 8) && row.key === primary &&
      row.reason === 'send-unresolved' && row.detail === name &&
      p.before.some(t => t.id === row.turnId && t.state === 'paused' && t.pause_reason === row.reason),
    'Incorrect paused row or recovery code');
    p.observed.codes[name] = row.code;
  }
  await resolve('retry', 'retry', false, 409);
  for (const action of ['abandon', 'retry']) {
    const receipt = await resolve(action, action, true);
    check(receipt.ok && receipt.turnId === id(action) && receipt.action === action && receipt.confirmed,
      'Resolution receipt mismatch');
    await resolve(action, action, true, 409);
  }
  const end = await api(s, '/api/turns');
  p.after = await db();
  check(end.pausedCount === 0 && end.paused.length === 0 && p.after.length === 2 &&
    p.after.every(t => t.state === 'resolved' && t.resolution_by === 'console' && t.ended_at > 0 &&
      ['retry', 'abandon'].includes(t.resolution) && t.id === id(t.resolution) &&
      end.turns.some(row => row.turnId === t.id && row.state === t.state && row.resolution === t.resolution)),
  'Resolution missing from SQLite or console');
  p.independentSideEffects.turn_ledger_turns = p.after;
}

async function driveIsolation(s, p) {
  p.before = await mode(s, 'mimic');
  const primaryHash = hash(fs.readFileSync(file(s, 'data/mode.json')));
  await withPeer(s, p, async peer => {
    await api(peer, '/api/status', undefined, { token: s.consoleToken, status: 401 });
    await api(s, '/api/status', undefined, { token: peer.consoleToken, status: 401 });
    await mode(peer, 'mimic');
    p.observed.peerMode = await changeMode(peer, 'chatonly');
    p.after = await mode(s, 'mimic');
    check(primaryHash === hash(fs.readFileSync(file(s, 'data/mode.json'))), 'Primary mode file changed');
    p.independentSideEffects.primaryModeFileUnchanged = true;
  });
}

async function driveCli(s, p) {
  const run = (...args) => JSON.parse(cli(s, [...args, '--runtime-root', s.runtimeRoot]));
  p.before = { desired: read(file(s, 'data/lifecycle/desired-state.json')).state };
  const help = cli(s, ['report', '--help']);
  const status = run('lifecycle', 'status');
  const list = run('tasks', 'list');
  const task = await runBackup(s, p);
  const runs = run('tasks', 'runs', '--task', 'backup', '--limit', '5');
  const matched = Array.isArray(runs.runs) && runs.runs.find(row => row.runId === task.runId);
  check(matched && matched.taskId === task.taskId && matched.state === task.state,
    'CLI history missing completed backup');
  const ids = list.tasks.map(row => row.id).sort();
  check(help.includes('her-cli report --runtime-root') && status.desired.state === 'running' &&
    status.owners.console.state === 'held' && status.owners.console.owner.identity.pid === s.pid &&
    JSON.stringify(ids) === JSON.stringify(inventory().tasks.sort()),
  'CLI diagnostics mismatch');
  p.observed.stdout = { help, desired: status.desired.state, console: status.owners.console.state,
    pid: status.owners.console.owner.identity.pid, ids, backupRunCount: runs.runs.length,
    matchedBackup: { runId: matched.runId, taskId: matched.taskId, state: matched.state } };
  p.after = { desired: read(file(s, 'data/lifecycle/desired-state.json')).state };
  check(p.before.desired === p.after.desired && p.after.desired === status.desired.state, 'Desired state changed');
  p.independentSideEffects.desiredFile = p.after.desired;
}

async function driveRefusals(s, p) {
  p.before = await mode(s, 'mimic');
  for (const [route, body, status, error] of [
    ['/api/test-send', { kind: 'group', id: 4201, message: 'synthetic' }, 503],
    ['/api/workspace/reset', { confirm: true }, 503],
    ['/api/settings/set', '{', 400, 'body must be a JSON object'],
    ['/api/settings/set', { value: 3 }, 400, 'setting is required'],
    ['/api/schedule/unknown', undefined, 404, 'unknown schedule route'],
    ['/api/schedule/history', {}, 405, 'method not allowed'],
    ['/api/tasks', undefined, 404, 'not found'],
  ]) {
    const reply = await api(s, route, body, { status });
    check(reply.error === (error ?? 'this operation is not available in the selected runtime yet'), 'Refusal reason mismatch');
    (p.observed.refusals ??= []).push({ route, status, reason: reply.error });
  }
  p.after = await mode(s, 'mimic');
  p.independentSideEffects.modeFile = p.after.disk;
}

// The fixture writes small, single-disk ZIPs. Never extract paths supplied by an archive.
function zipEntries(bytes) {
  const end = bytes.lastIndexOf(Buffer.from([80, 75, 5, 6]));
  check(end >= 0 && end + 22 === bytes.length, 'Missing ZIP directory');
  const directory = bytes.readUInt32LE(end + 16);
  const entries = new Map();
  let offset = directory;
  for (let i = 0; i < bytes.readUInt16LE(end + 10); ++i) {
    check(bytes.readUInt32LE(offset) === 0x02014b50, 'Invalid ZIP entry');
    const length = bytes.readUInt16LE(offset + 28);
    const name = bytes.toString('utf8', offset + 46, offset + 46 + length);
    const local = bytes.readUInt32LE(offset + 42);
    const method = bytes.readUInt16LE(offset + 10);
    let size = bytes.readUInt32LE(offset + 20);
    let unpacked = bytes.readUInt32LE(offset + 24);
    // Rust sets large_file(true) on payloads, even for tiny SQLite snapshots.
    if (size === 0xffffffff) {
      const extra = offset + 46 + length;
      const limit = extra + bytes.readUInt16LE(offset + 30);
      let field = extra;
      while (field + 4 <= limit && bytes.readUInt16LE(field) !== 1) field += 4 + bytes.readUInt16LE(field + 2);
      check(unpacked === 0xffffffff && field + 20 <= limit && bytes.readUInt16LE(field + 2) >= 16,
        'Missing ZIP64 member sizes');
      unpacked = Number(bytes.readBigUInt64LE(field + 4));
      size = Number(bytes.readBigUInt64LE(field + 12));
    }
    check(!entries.has(name) && bytes.readUInt32LE(local) === 0x04034b50 &&
      bytes.readUInt16LE(local + 8) === method && [0, 8].includes(method) &&
      bytes.readUInt16LE(local + 26) === length && bytes.toString('utf8', local + 30, local + 30 + length) === name,
    'Invalid or duplicate ZIP member');
    const start = local + 30 + length + bytes.readUInt16LE(local + 28);
    check(start + size <= directory, 'Invalid ZIP member size');
    const data = bytes.subarray(start, start + size);
    entries.set(name, () => {
      const payload = method === 0 ? data : inflateRawSync(data, { maxOutputLength: 64 << 20 });
      check(payload.length === unpacked, 'ZIP member length mismatch');
      return payload;
    });
    offset += 46 + length + bytes.readUInt16LE(offset + 30) + bytes.readUInt16LE(offset + 32);
  }
  return entries;
}

async function verifyRollback(s, archive, mandatory, expected) {
  const bytes = fs.readFileSync(plain(archive));
  const entries = zipEntries(bytes);
  check(mandatory.concat('manifest.json').every(name => entries.has(name)), 'Incomplete rollback ZIP');
  const manifest = JSON.parse(entries.get('manifest.json')());
  check(manifest.version === 1 && Object.keys(manifest.files).length === entries.size - 1, 'Invalid rollback manifest');
  let settingsDb;
  for (const [name, unpack] of entries) {
    if (name === 'manifest.json') continue;
    const data = unpack();
    const digest = manifest.files[name];
    check(digest?.size === data.length && digest.sha256 === hash(data), 'Rollback member digest mismatch');
    if (name === 'settings.db') settingsDb = data;
  }
  const rollbackStdout = cli(s, ['backup', 'restore', archive, '--runtime-root', s.runtimeRoot, '--preview']);
  const rollbackResult = JSON.parse(rollbackStdout.trim().split(/\r?\n/).at(-1));
  const rollbackPreview = rollbackResult.preview;
  check(rollbackResult.ok && rollbackPreview?.scope === 'everything' && mandatory.every(n => rollbackPreview.contents.includes(n)) &&
    rollbackPreview.replaces.includes('data/settings.db') && /^[a-f0-9]{64}$/.test(rollbackPreview.confirmation),
    'Rollback archive failed restore preview');
  const snapshot = plain(path.join(s.runDir, 'tmp', randomUUID() + '.db'));
  fs.writeFileSync(snapshot, settingsDb, { flag: 'wx', mode: 0o600 });
  try {
    const rows = await query(s, 'rollback', 'SELECT value FROM settings WHERE key=?', [setting], snapshot);
    check(rows.length === 1 && JSON.parse(rows[0].value) === expected, 'Rollback settings sentinel mismatch');
    return { name: path.basename(archive), sha256: hash(bytes), entries: entries.size, wakeQuietMs: expected, previewScope: rollbackPreview.scope };
  } finally {
    fs.unlinkSync(snapshot);
  }
}

async function runBackup(s, p) {
  const policy = (await api(s, '/api/backups/settings')).settings;
  check(policy.includeState && path.relative(policy.resolvedDir, file(s, 'backups')) === '',
    'Unexpected backup policy or destination');
  const note = await api(s, '/api/memory/write', { key: primary, content: 'Synthetic backup ' + randomUUID() },
    { agent: social(s, primary) });
  check(note.ok && Number.isInteger(note.id), 'Missing memory fixture');
  const requestId = randomUUID();
  const task = await api(s, '/api/schedule/system:backup/run', { confirm: true, requestId }, { status: 202 });
  check(task.ok && typeof task.runId === 'string' && /^[a-z0-9-]{1,96}$/.test(task.runId), 'Invalid backup receipt');
  const deadline = Date.now() + 60000;
  do {
    const { run } = await api(s, '/api/schedule/runs/' + task.runId);
    check(run.runId === task.runId && run.taskId === 'backup' && run.requestId === requestId, 'Backup identity mismatch');
    p.observed.task = { runId: run.runId, taskId: run.taskId, state: run.state };
    if (run.state === 'succeeded') return p.observed.task;
    check(['queued', 'running'].includes(run.state) && Date.now() < deadline, 'Backup failed or timed out');
    await delay(250);
  } while (true);
}

async function driveBackup(s, p) {
  p.before = await timing(s);
  const before = new Set((await api(s, '/api/backups')).backups.map(b => b.name));
  await runBackup(s, p);
  const created = (await api(s, '/api/backups')).backups.filter(b => !before.has(b.name));
  const [archive] = created;
  check(created.length === 1 && archive.result === 'verified' && /^[^/\\:]+\.zip$/.test(archive.name), 'Expected one verified ZIP');
  const destination = plain(file(s, 'backups'));
  const zip = plain(path.join(destination, archive.name));
  check(fs.lstatSync(zip).isFile(), 'Archive file unavailable');
  const bytes = fs.readFileSync(zip);
  const names = [...zipEntries(bytes).keys()];
  const mandatory = ['config.json', 'memory.db', 'settings.db', 'state/social-v2.json'];
  check(bytes.length === archive.size && mandatory.concat('manifest.json').every(n => names.includes(n)),
    'Backup size or contents mismatch');
  p.independentSideEffects.archive = { name: archive.name, size: bytes.length, sha256: hash(bytes), names };
  p.observed.changed = await mutate(s, p.before);
  const body = { archive: archive.name, memoryOnly: false };
  const { preview } = await api(s, '/api/backups/restore/preview', body);
  check(preview.scope === 'everything' && mandatory.every(n => preview.contents.includes(n)) &&
    preview.replaces.includes('data/settings.db') && /^[a-f0-9]{64}$/.test(preview.confirmation), 'Invalid restore plan');
  p.observed.preview = { scope: preview.scope, replaces: preview.replaces };
  await api(s, '/api/backups/restore', body, { status: 400 });

  // RealControl launches a resident supervisor. Never queue that from a headless fixture.
  // Restrict confirmed execution to the parity binary and an empty sibling directory.
  const image = fs.readFileSync(s.executablePath);
  if (!['HER_TEST_RESTORE_CONTROL', 'HER_TEST_RESTORE_HEALTH', 'restore fixture '].every(k => image.includes(k))) {
    blocked('Confirmed restore requires a parity-clock her-cli. Archive and preview completed.');
  }
  const dir = fs.mkdtempSync(path.join(s.runDir, 'restore-'));
  const copy = path.join(dir, process.platform === 'win32' ? 'her-cli.exe' : 'her-cli');
  fs.copyFileSync(s.executablePath, copy, fs.constants.COPYFILE_EXCL);
  p.observed.stoppedPid = s.pid;
  p.observed.stoppedCreationTime = s.creationTime;
  await stop(s);
  const existing = fs.readdirSync(destination);
  const stdout = cli({ ...s, executablePath: copy },
    ['backup', 'restore', zip, '--runtime-root', s.runtimeRoot, '--confirm', preview.confirmation], true);
  const lines = stdout.split(/\r?\n/);
  const result = JSON.parse(lines.at(-1));
  check(lines.includes('restore fixture snapshot') && lines.includes('restore fixture health') &&
    result.ok && result.result === 'succeeded', 'Missing snapshot or verification barrier');
  const rollback = result.preRestoreBackup;
  check(typeof rollback === 'string' && path.isAbsolute(rollback) && /\.zip$/i.test(rollback) &&
    path.relative(destination, path.dirname(rollback)) === '' && path.relative(zip, rollback) !== '' &&
    !existing.some(name => path.relative(path.join(destination, name), rollback) === '') &&
    fs.lstatSync(plain(rollback)).isFile(), 'Expected a new rollback ZIP in the selected destination');
  p.independentSideEffects.preRestoreBackup = await verifyRollback(s, rollback, mandatory, p.observed.changed.value);
  p.observed.restore = result.result;
  const restarted = await start(s);
  p.observed.restartedPid = restarted.pid;
  check(restarted.pid !== p.observed.stoppedPid || restarted.creationTime !== p.observed.stoppedCreationTime,
    'Expected a fresh console owner');
  p.after = await timing(s);
  check(p.after.value === p.before.value && p.after.value !== p.observed.changed.value, 'Restored sentinel mismatch');
  p.independentSideEffects.restoredSettingsDb = p.after.value;
}

const drivers = new Map([
  ['console-status-and-mode', [driveMode, 'Switch to chatonly and restore mimic', 'Status and mode file agree, generation changes']],
  ['auth-and-security-tokens', [driveAuth, 'Set up browser and rotate machine credential', 'Old grants rejected, new header accepted', 'multi-session']],
  ['conversation-admission-and-access', [driveScope, 'Admit then remove the second synthetic group', 'Checked lists, status, read authorization and social state agree']],
  ['settings-and-audit-undo', [driveSettings, 'Change reply.wakeQuietMs then undo', 'Store and history reflect both writes, config binding stable']],
  ['backup-and-restore', [driveBackup, 'Run backup, change timing, preview, confirm CLI restore and restart', 'Verified ZIP and original timing after restart', 'populated']],
  ['turn-recovery-and-pause', [driveTurns, 'Resolve interrupted turns', 'Unconfirmed retry refused, confirmed retry and abandon resolved', 'interrupted']],
  ['multi-instance-isolation', [driveIsolation, 'Change only the peer mode', 'Cross-credentials refused, primary unchanged, peer removed', 'multi-instance']],
  ['cli-lifecycle-and-diagnostics', [driveCli, 'Read diagnostics and run a backup', 'Held console, complete registry and matching successful task history']],
  ['unavailable-endpoints-and-refusals', [driveRefusals, 'Submit unsupported and invalid requests', 'Exact 503, 400, 404 and 405 refusals']],
]);

async function drive(s, feature) {
  check(drivers.has(feature), 'Unknown or manual feature. See features/README.md');
  const [fn, action, expected, fixtureProfile = 'configured'] = drivers.get(feature);
  const p = {
    commit: s.commit, executableSha256: s.executableSha256, platform: s.platform, runId: s.runId,
    fixtureProfile, feature, action, expected, observed: {}, independentSideEffects: {},
    standInBoundaries: ['Headless console, synthetic identities and loopback refusal endpoints. No live bridge or delivery.'],
    status: 'not-run', before: null, after: null,
  };
  if (fn === driveBackup) p.standInBoundaries.push('Parity restore controls replace supervisor and internal health. Real console restarted separately.');
  if (fn === driveTurns) p.standInBoundaries.push('Resolved ledger decisions only. No bridge settlement or resend.');
  actions(s, feature);
  try {
    await doctor(s);
    if (['multi-session', 'populated', 'interrupted'].includes(fixtureProfile)) {
      await withPeer(s, p, peer => fn(peer, p));
    } else {
      await fn(s, p);
    }
    await doctor(s);
    p.status = 'pass';
  } catch (e) {
    p.status = e.blocked ? 'blocked' : 'fail';
    p.observed.error = e instanceof SyntaxError ? 'Invalid JSON result' : e.message;
    process.exitCode = 1;
  } finally {
    const { before, after, ...proof } = p;
    evidence(s, feature + '/before.json', before);
    evidence(s, feature + '/after.json', after);
    evidence(s, feature + '/side-effects.json', proof.independentSideEffects);
    evidence(s, feature + '/proof.json', proof);
  }
  return { feature, status: p.status, error: p.observed.error };
}

async function main([command, ...args]) {
  const opts = Object.create(null);
  const allowed = { launch: ['cli', 'run-dir', 'evidence-dir', 'state', 'commit'], doctor: ['state'],
    drive: ['state', 'feature'], cleanup: ['state'], reconcile: [] };
  check(Object.hasOwn(allowed, command), 'Expected launch, doctor, drive, reconcile or cleanup');
  for (let i = 0; i < args.length; i += 2) {
    const name = args[i].slice(2);
    check(args[i].startsWith('--') && allowed[command].includes(name) && !opts[name] &&
      args[i + 1] && !args[i + 1].startsWith('--'), 'Invalid or duplicate option');
    opts[name] = args[i + 1];
  }
  if (command === 'reconcile') return reconcile();
  if (command === 'launch') {
    check(opts.cli && opts['run-dir'] && opts['evidence-dir'], 'Provide --cli, --run-dir and --evidence-dir');
    const { pid, port, runId, statePath, evidenceDir } = await launch(opts);
    return { pid, port, runId, statePath, evidenceDir };
  }
  check(opts.state, 'Provide --state');
  const s = loadState(opts.state);
  if (command === 'doctor') return doctor(s);
  if (command === 'cleanup') return cleanup(s);
  return drive(s, opts.feature);
}

main(process.argv.slice(2)).then(result => {
  if (result) console.log(JSON.stringify(result));
}).catch(e => {
  console.error(e instanceof SyntaxError ? 'Invalid JSON result' : e.message);
  process.exitCode = 1;
});
