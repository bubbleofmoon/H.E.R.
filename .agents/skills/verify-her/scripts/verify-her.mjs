#!/usr/bin/env node
import { execFileSync, spawn } from 'node:child_process';
import crypto from 'node:crypto';
import fs from 'node:fs/promises';
import http from 'node:http';
import net from 'node:net';
import path from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';

const CONSOLE_TOKEN = 'verify-her-console-token';
const GROUP_ID = 4201;
const GROUP_KEY = `group:${GROUP_ID}`;
const OWNER_ID = 8808;
const OWNER_MARKER = '.verify-her-owned.json';
const OWNER_MARKER_TAG = 'verify-her-owned';

function parseArgs(argv) {
  const [command, ...rest] = argv;
  const opts = {};
  for (let i = 0; i < rest.length; i += 1) {
    const item = rest[i];
    if (!item.startsWith('--')) continue;
    const key = item.slice(2);
    const next = rest[i + 1];
    if (next !== undefined && !next.startsWith('--')) {
      opts[key] = next;
      i += 1;
    } else {
      opts[key] = true;
    }
  }
  return { command, opts };
}

function required(opts, key) {
  const value = opts[key];
  if (!value || value === true) {
    throw new Error(`Missing required flag --${key}`);
  }
  return String(value);
}

function normPath(p) {
  const resolved = path.resolve(p);
  return process.platform === 'win32' ? resolved.toLowerCase() : resolved;
}

function pathsOverlap(a, b) {
  const na = normPath(a);
  const nb = normPath(b);
  const sep = path.sep;
  return na === nb || na.startsWith(nb + sep) || nb.startsWith(na + sep);
}

function protectedRoots() {
  const roots = [];
  if (process.platform === 'win32') {
    roots.push('C:\\qqbot');
  }
  for (const key of ['HER_INSTALL_ROOT', 'HER_RUNTIME_ROOT']) {
    const val = process.env[key];
    if (val && val.trim()) {
      roots.push(path.resolve(val.trim()));
    }
  }
  return roots;
}

function assertSafeRunDir(runDir, evidenceDir) {
  const resolvedRun = path.resolve(runDir);
  if (resolvedRun === path.parse(resolvedRun).root) {
    throw new Error(`Refusing filesystem root as --run-dir: ${resolvedRun}`);
  }
  for (const root of protectedRoots()) {
    if (pathsOverlap(resolvedRun, root)) {
      throw new Error(`Refusing protected path overlap for --run-dir (${resolvedRun} vs ${root})`);
    }
  }
  if (evidenceDir && pathsOverlap(resolvedRun, evidenceDir)) {
    throw new Error(`Refusing overlapping --run-dir (${resolvedRun}) and --evidence-dir (${path.resolve(evidenceDir)})`);
  }
}

async function ensureFreshRunDir(runDir) {
  const entries = await fs.readdir(runDir).catch((err) => {
    if (err?.code === 'ENOENT') return null;
    throw err;
  });
  if (entries !== null && entries.length > 0) {
    throw new Error(`Refusing non-empty --run-dir: ${runDir} (${entries.length} entries present)`);
  }
  await fs.mkdir(runDir, { recursive: true });
}

function processStartId(pid) {
  if (!Number.isInteger(pid) || pid <= 0) return null;
  try {
    if (process.platform === 'linux') {
      const stat = execFileSync('/bin/cat', [`/proc/${pid}/stat`], {
        encoding: 'utf8',
        stdio: ['ignore', 'pipe', 'ignore'],
      });
      const closeIdx = stat.lastIndexOf(')');
      if (closeIdx === -1) return null;
      const fields = stat.slice(closeIdx + 2).trim().split(/\s+/);
      return fields[19] ? `linux:${fields[19]}` : null;
    }
    if (process.platform === 'win32') {
      const out = execFileSync(
        'powershell.exe',
        [
          '-NoProfile',
          '-NonInteractive',
          '-Command',
          `$p = Get-Process -Id ${pid} -ErrorAction Stop; $p.StartTime.ToUniversalTime().ToString('o')`,
        ],
        {
          encoding: 'utf8',
          windowsHide: true,
          timeout: 5000,
          stdio: ['ignore', 'pipe', 'ignore'],
        },
      ).trim();
      return out ? `win:${out}` : null;
    }
  } catch {
    return null;
  }
  return null;
}

function freePort() {
  return new Promise((resolve, reject) => {
    const srv = net.createServer();
    srv.once('error', reject);
    srv.listen(0, '127.0.0.1', () => {
      const addr = srv.address();
      const port = typeof addr === 'object' && addr ? addr.port : 0;
      srv.close((err) => (err ? reject(err) : resolve(port)));
    });
  });
}

function httpJson(origin, route, { method = 'GET', token = null, body = null } = {}) {
  const url = new URL(route, origin);
  const payload = body === null ? null : Buffer.from(JSON.stringify(body), 'utf8');
  const headers = {};
  if (token) headers['x-console-token'] = token;
  if (payload) {
    headers['content-type'] = 'application/json';
    headers['content-length'] = String(payload.length);
  }
  return new Promise((resolve, reject) => {
    const req = http.request(
      {
        hostname: url.hostname,
        port: url.port,
        path: url.pathname + url.search,
        method,
        headers,
        timeout: 5000,
      },
      (res) => {
        const chunks = [];
        res.on('data', (c) => chunks.push(c));
        res.on('end', () => {
          const text = Buffer.concat(chunks).toString('utf8');
          let json = null;
          try {
            json = text ? JSON.parse(text) : null;
          } catch {
            json = null;
          }
          resolve({ status: res.statusCode ?? 0, text, json });
        });
      },
    );
    req.on('timeout', () => req.destroy(new Error(`HTTP timeout: ${method} ${route}`)));
    req.on('error', reject);
    if (payload) req.write(payload);
    req.end();
  });
}

function isAlive(pid) {
  try {
    process.kill(pid, 0);
    return true;
  } catch {
    return false;
  }
}

function killPidBestEffort(pid) {
  if (!pid || !isAlive(pid)) return false;
  try {
    process.kill(pid, 'SIGKILL');
    return true;
  } catch {
    return false;
  }
}

function parseLastJsonLine(stdout) {
  const lines = String(stdout ?? '')
    .split(/\r?\n/)
    .map((l) => l.trim())
    .filter((l) => l.length > 0);
  if (lines.length === 0) return { parsed: null, parseError: 'stdout is empty' };
  const last = lines[lines.length - 1];
  try {
    return { parsed: JSON.parse(last), parseError: null };
  } catch (err) {
    return { parsed: null, parseError: err instanceof Error ? err.message : String(err) };
  }
}

function runCli(cliPath, args, env) {
  return new Promise((resolve, reject) => {
    const child = spawn(cliPath, args, {
      env,
      windowsHide: true,
      stdio: ['ignore', 'pipe', 'pipe'],
    });
    let stdout = '';
    let stderr = '';
    child.stdout.setEncoding('utf8').on('data', (d) => { stdout += d; });
    child.stderr.setEncoding('utf8').on('data', (d) => { stderr += d; });
    child.once('error', reject);
    child.once('close', (code) => resolve({ code: code ?? -1, stdout, stderr }));
  });
}

async function seedRuntime(root, port, backupDir) {
  for (const dir of [
    'config',
    'data/lifecycle',
    'data/logs',
    'resources/audio',
    'user/dsh',
  ]) {
    await fs.mkdir(path.join(root, dir), { recursive: true });
  }
  await fs.mkdir(backupDir, { recursive: true });
  const writeJson = (rel, value) =>
    fs.writeFile(path.join(root, rel), `${JSON.stringify(value, null, 2)}\n`, 'utf8');

  await writeJson('dependencies.json', {
    model: 'http://127.0.0.1:1',
    onebot: 'http://127.0.0.1:1',
    onebot_ws: 'ws://127.0.0.1:1',
  });
  await writeJson('config/config.json', {
    ownerQQ: OWNER_ID,
    consoleToken: CONSOLE_TOKEN,
    consolePort: port,
    allow: { private: [String(OWNER_ID)], groups: [GROUP_ID] },
    rollout: { enabled: true, rustGroups: [GROUP_KEY] },
    socialV2: {
      wake: { batchWindowMs: 3000, maxWakePerMinute: 8, maxWakePerHour: 24, preSleepWaitMs: 300000 },
      social: { skipProbability: 0.0 },
      send: { mergeMultiIntoOne: true, maxMessageChars: 500, maxSendPerMinute: 20, maxSendPerHour: 100 },
      wait: { minMs: 100, defaultMs: 1000, maxMs: 4000 },
      sticker: { enabled: false },
      voice: { enabled: false },
    },
    slang: { enabled: false },
    backup: { dir: backupDir },
    time: { zone: 'UTC' },
  });
  await writeJson('data/mode.json', { mode: 'mimic', closedAgentPreset: '' });
  await writeJson('data/social-v2.json', {
    paused: false,
    conversations: {
      [GROUP_KEY]: {
        agentToken: 'verify-tok-group-aaaa-bbbb-cccc',
        unread: [],
        recentMessages: [],
        wakeConfig: {
          mode: 'diving',
          infinite: true,
          sleepUntil: null,
          triggers: { atMention: true, nameMention: false, question: false, poke: false, anyMessage: false, probability: 0, keywords: [], speakerIds: [] },
          batchWindowMs: 3000,
          lastWakeAt: 0,
          wakeCount: 0,
          noActionCount: 0,
          confirmedAt: 1000,
          confirmedBy: 'set_wake_config',
        },
        wakeTimes: [],
        sendTimes: [],
      },
    },
  });
  // Matches her/src/lifecycle.rs::DESIRED_FILE ("desired-state.json") and DesiredRecord schema.
  await writeJson('data/lifecycle/desired-state.json', {
    v: 1,
    state: 'running',
    by: 'verify-her',
    reason: 'verify-her',
    at: Date.now(),
    revision: 1,
  });
}

function isolatedEnv(installRoot) {
  const env = { ...process.env };
  delete env.HER_RUNTIME_ROOT;
  return {
    ...env,
    HER_INSTALL_ROOT: installRoot,
    HER_TEST_BLOCK_PUBLIC_HOSTS: '1',
    HER_REQUIRE_UI_DIST: '1',
  };
}

async function cmdLaunch(opts) {
  const cliPath = path.resolve(required(opts, 'cli'));
  const runDir = path.resolve(required(opts, 'run-dir'));
  const evidenceDir = path.resolve(required(opts, 'evidence-dir'));
  const statePath = path.resolve(required(opts, 'state'));

  // Refuse protected or non-empty run directories BEFORE writing any file.
  assertSafeRunDir(runDir, evidenceDir);
  await ensureFreshRunDir(runDir);

  const runtimeRoot = path.join(runDir, 'runtime');
  const installRoot = path.join(runDir, 'install');
  const backupDir = path.join(runDir, 'backups');
  const stderrPath = path.join(evidenceDir, 'console.stderr.log');
  const markerPath = path.join(runDir, OWNER_MARKER);
  const runToken = crypto.randomUUID();

  await fs.mkdir(evidenceDir, { recursive: true });
  await fs.mkdir(installRoot, { recursive: true });
  await fs.writeFile(
    markerPath,
    `${JSON.stringify({ marker: OWNER_MARKER_TAG, runToken, runDir, evidenceDir, createdAt: new Date().toISOString() }, null, 2)}\n`,
    'utf8',
  );

  const port = await freePort();
  const origin = `http://127.0.0.1:${port}`;
  await seedRuntime(runtimeRoot, port, backupDir);

  const stderrHandle = await fs.open(stderrPath, 'a');
  let child;
  try {
    child = spawn(
      cliPath,
      ['--runtime-root', runtimeRoot, '--console-serve', '--console-port', String(port)],
      {
        cwd: runtimeRoot,
        env: isolatedEnv(installRoot),
        windowsHide: true,
        detached: true,
        stdio: ['ignore', 'ignore', stderrHandle.fd],
      },
    );
  } finally {
    await stderrHandle.close();
  }

  try {
    const deadline = Date.now() + 10000;
    let health = null;
    while (Date.now() < deadline && child.exitCode === null) {
      try {
        const res = await httpJson(origin, '/api/health');
        if (res.status === 200 && res.json?.ok && res.json.pid === child.pid && res.json.port === port) {
          health = res.json;
          break;
        }
      } catch {
        // retry until ready
      }
      await delay(100);
    }
    if (!health) {
      const stderr = await fs.readFile(stderrPath, 'utf8').catch(() => '');
      throw new Error(`Console failed health check on ${origin}. stderr:\n${stderr.slice(-2000)}`);
    }

    const statusRes = await httpJson(origin, '/api/status', { token: CONSOLE_TOKEN });
    if (statusRes.status !== 200) {
      throw new Error(`Console /api/status returned ${statusRes.status}: ${statusRes.text}`);
    }

    const processStart = processStartId(child.pid);
    const state = {
      pid: child.pid,
      port,
      origin,
      cliPath,
      runDir,
      runtimeRoot,
      installRoot,
      backupDir,
      evidenceDir,
      runToken,
      markerPath,
      processStart,
      startedAt: new Date().toISOString(),
    };
    await fs.mkdir(path.dirname(statePath), { recursive: true });
    await fs.writeFile(statePath, `${JSON.stringify(state, null, 2)}\n`, 'utf8');
    child.unref();
    console.log(JSON.stringify({ ok: true, pid: state.pid, port: state.port, origin, statePath }));
  } catch (err) {
    killPidBestEffort(child?.pid);
    throw err;
  }
}

async function readState(opts) {
  const statePath = path.resolve(required(opts, 'state'));
  const raw = await fs.readFile(statePath, 'utf8');
  return JSON.parse(raw);
}

async function cmdDoctor(opts) {
  const state = await readState(opts);
  const alive = isAlive(state.pid);
  const health = alive ? await httpJson(state.origin, '/api/health').catch((e) => ({ status: 0, error: String(e) })) : null;
  const status = alive ? await httpJson(state.origin, '/api/status', { token: CONSOLE_TOKEN }).catch((e) => ({ status: 0, error: String(e) })) : null;
  const rootExists = await fs.stat(state.runtimeRoot).then((s) => s.isDirectory(), () => false);
  const ok = Boolean(
    alive &&
    rootExists &&
    health?.status === 200 &&
    health.json?.ok === true &&
    health.json.pid === state.pid &&
    health.json.port === state.port &&
    status?.status === 200,
  );
  const report = {
    ok,
    pid: state.pid,
    alive,
    rootExists,
    healthStatus: health?.status ?? 0,
    healthPid: health?.json?.pid ?? null,
    healthPort: health?.json?.port ?? null,
    statusHttp: status?.status ?? 0,
    origin: state.origin,
  };
  console.log(JSON.stringify(report, null, 2));
  if (!ok) process.exit(1);
}

async function driveConsoleStatusAndMode(state) {
  const modePath = path.join(state.runtimeRoot, 'data/mode.json');
  const readModeFile = () => fs.readFile(modePath, 'utf8').then((t) => JSON.parse(t), () => null);

  const before = await httpJson(state.origin, '/api/status', { token: CONSOLE_TOKEN });
  const fileBefore = await readModeFile();
  const result = {
    feature: 'console-status-and-mode',
    ok: false,
    beforeStatus: before.status,
    beforeModeFile: fileBefore,
    switchToChatStatus: null,
    afterChatHttp: null,
    afterChatModeFile: null,
    afterChatModeStatus: null,
    restoreMimicStatus: null,
    afterRestoreHttp: null,
    afterRestoreModeFile: null,
    afterRestoreModeStatus: null,
    error: null,
  };
  if (before.status !== 200) {
    result.error = `status before failed: ${before.status}`;
    return result;
  }

  const switchToChat = await httpJson(state.origin, '/api/mode', {
    method: 'POST',
    token: CONSOLE_TOKEN,
    body: { mode: 'chatonly' },
  });
  result.switchToChatStatus = switchToChat.status;
  if (switchToChat.status !== 200) {
    result.error = `POST /api/mode chatonly failed: ${switchToChat.status}`;
    return result;
  }
  const afterChat = await httpJson(state.origin, '/api/status', { token: CONSOLE_TOKEN });
  const fileAfterChat = await readModeFile();
  result.afterChatHttp = afterChat.status;
  result.afterChatModeFile = fileAfterChat;
  result.afterChatModeStatus = afterChat.json?.mode ?? null;

  const restoreMimic = await httpJson(state.origin, '/api/mode', {
    method: 'POST',
    token: CONSOLE_TOKEN,
    body: { mode: 'mimic' },
  });
  result.restoreMimicStatus = restoreMimic.status;
  if (restoreMimic.status !== 200) {
    result.error = `POST /api/mode mimic failed: ${restoreMimic.status}`;
    return result;
  }
  const afterRestore = await httpJson(state.origin, '/api/status', { token: CONSOLE_TOKEN });
  const fileAfterRestore = await readModeFile();
  result.afterRestoreHttp = afterRestore.status;
  result.afterRestoreModeFile = fileAfterRestore;
  result.afterRestoreModeStatus = afterRestore.json?.mode ?? null;

  result.ok = Boolean(
    afterChat.status === 200 &&
    afterChat.json?.mode === 'chatonly' &&
    fileAfterChat?.mode === 'chatonly' &&
    afterRestore.status === 200 &&
    afterRestore.json?.mode === 'mimic' &&
    fileAfterRestore?.mode === 'mimic',
  );
  if (!result.ok) {
    result.error = 'Mode transition mismatch between /api/status and data/mode.json';
  }
  return result;
}

async function driveConversationAdmission(state) {
  const env = isolatedEnv(state.installRoot);
  const target = 'group:4202';
  const admit = await runCli(state.cliPath, ['conversation', 'admit', target, '--runtime-root', state.runtimeRoot, '--confirm'], env);
  const admitParsed = parseLastJsonLine(admit.stdout);
  const afterAdmit = await httpJson(state.origin, '/api/status', { token: CONSOLE_TOKEN });
  const remove = await runCli(state.cliPath, ['conversation', 'remove', target, '--runtime-root', state.runtimeRoot, '--confirm'], env);
  const removeParsed = parseLastJsonLine(remove.stdout);
  const afterRemove = await httpJson(state.origin, '/api/status', { token: CONSOLE_TOKEN });
  const admitJson = admitParsed.parsed;
  const removeJson = removeParsed.parsed;
  const ok = Boolean(
    admit.code === 0 &&
    remove.code === 0 &&
    !admitParsed.parseError &&
    !removeParsed.parseError &&
    admitJson?.ok === true &&
    removeJson?.ok === true &&
    Array.isArray(admitJson?.changed) &&
    admitJson.changed.includes('rollout.rustGroups') &&
    Array.isArray(removeJson?.revoked) &&
    removeJson.revoked.includes(target) &&
    afterAdmit.status === 200 &&
    afterRemove.status === 200,
  );
  return {
    feature: 'conversation-admission',
    ok,
    target,
    admitExit: admit.code,
    admit: admitJson,
    admitParseError: admitParsed.parseError,
    admitStderr: admit.stderr.trim(),
    afterAdmitStatusHttp: afterAdmit.status,
    removeExit: remove.code,
    remove: removeJson,
    removeParseError: removeParsed.parseError,
    removeStderr: remove.stderr.trim(),
    afterRemoveStatusHttp: afterRemove.status,
  };
}

async function driveTurnRecoveryAndPause(state) {
  const turns = await httpJson(state.origin, '/api/turns', { token: CONSOLE_TOKEN });
  const ok = Boolean(
    turns.status === 200 &&
    turns.json &&
    typeof turns.json === 'object' &&
    typeof turns.json.pausedCount === 'number' &&
    Array.isArray(turns.json.turns) &&
    Array.isArray(turns.json.paused),
  );
  return {
    feature: 'turn-recovery-and-pause',
    ok,
    httpStatus: turns.status,
    pausedCount: typeof turns.json?.pausedCount === 'number' ? turns.json.pausedCount : null,
    summaryKeys: turns.json && typeof turns.json === 'object' ? Object.keys(turns.json).sort() : [],
    error: ok ? null : 'GET /api/turns did not return valid {turns, paused, pausedCount} JSON',
  };
}

async function driveBackupAndSettings(state) {
  const env = isolatedEnv(state.installRoot);
  const lifecycle = await runCli(state.cliPath, ['lifecycle', 'status', '--runtime-root', state.runtimeRoot], env);
  const tasks = await runCli(state.cliPath, ['tasks', 'list', '--runtime-root', state.runtimeRoot], env);
  const lifecycleStdout = lifecycle.stdout.trim();
  const tasksStdout = tasks.stdout.trim();
  const ok = Boolean(
    lifecycle.code === 0 &&
    tasks.code === 0 &&
    lifecycleStdout.length > 0 &&
    tasksStdout.length > 0,
  );
  return {
    feature: 'backup-and-settings',
    ok,
    lifecycleExit: lifecycle.code,
    lifecycleStdout,
    tasksExit: tasks.code,
    tasksStdout,
    error: ok ? null : 'lifecycle status or tasks list failed or returned empty stdout',
  };
}

async function cmdDrive(opts) {
  const state = await readState(opts);
  const feature = required(opts, 'feature');
  const drivers = {
    'console-status-and-mode': driveConsoleStatusAndMode,
    'conversation-admission': driveConversationAdmission,
    'turn-recovery-and-pause': driveTurnRecoveryAndPause,
    'backup-and-settings': driveBackupAndSettings,
  };
  const fn = drivers[feature];
  if (!fn) {
    throw new Error(`Unknown feature "${feature}". Expected one of: ${Object.keys(drivers).join(', ')}`);
  }
  let proof;
  try {
    proof = await fn(state);
  } catch (err) {
    proof = {
      feature,
      ok: false,
      error: err instanceof Error ? err.message : String(err),
    };
  }
  const outDir = path.join(state.evidenceDir, feature);
  await fs.mkdir(outDir, { recursive: true });
  const proofPath = path.join(outDir, 'proof.json');
  await fs.writeFile(
    proofPath,
    `${JSON.stringify({ recordedAt: new Date().toISOString(), origin: state.origin, pid: state.pid, ...proof }, null, 2)}\n`,
    'utf8',
  );
  console.log(JSON.stringify({ ok: proof.ok, feature, proofPath }));
  if (!proof.ok) process.exit(1);
}

async function cmdCleanup(opts) {
  const state = await readState(opts);
  if (!state.runDir || !state.evidenceDir || !state.runToken) {
    throw new Error('Refusing cleanup: state file missing runDir, evidenceDir, or runToken');
  }
  assertSafeRunDir(state.runDir, state.evidenceDir);

  const markerPath = path.join(state.runDir, OWNER_MARKER);
  let marker;
  try {
    marker = JSON.parse(await fs.readFile(markerPath, 'utf8'));
  } catch {
    throw new Error(`Refusing cleanup: missing or invalid ownership marker at ${markerPath}`);
  }
  if (
    marker?.marker !== OWNER_MARKER_TAG ||
    marker?.runToken !== state.runToken ||
    normPath(marker?.runDir ?? '') !== normPath(state.runDir)
  ) {
    throw new Error(`Refusing cleanup: ownership marker mismatch at ${markerPath}`);
  }

  let killed = false;
  if (state.pid && isAlive(state.pid)) {
    const health = await httpJson(state.origin, '/api/health').catch(() => null);
    const healthMatches = Boolean(
      health?.status === 200 &&
      health.json?.ok === true &&
      health.json.pid === state.pid &&
      health.json.port === state.port,
    );
    const currentStart = state.processStart ? processStartId(state.pid) : null;
    const startMatches = Boolean(state.processStart && currentStart && currentStart === state.processStart);
    if (!healthMatches && !startMatches) {
      throw new Error(`Refusing cleanup: live PID ${state.pid} failed identity verification (stale or foreign process)`);
    }
    killed = killPidBestEffort(state.pid);
    const deadline = Date.now() + 5000;
    while (Date.now() < deadline && isAlive(state.pid)) {
      await delay(50);
    }
  }
  const stillAlive = state.pid ? isAlive(state.pid) : false;
  if (stillAlive) {
    throw new Error(`Refusing to remove ${state.runDir}: PID ${state.pid} is still alive`);
  }
  await fs.rm(state.runDir, { recursive: true, force: true });
  const evidenceExists = await fs.stat(state.evidenceDir).then((s) => s.isDirectory(), () => false);
  const report = {
    ok: !stillAlive && evidenceExists,
    pid: state.pid,
    killed,
    stillAlive,
    runDirRemoved: !(await fs.stat(state.runDir).then(() => true, () => false)),
    evidenceDirPreserved: evidenceExists,
    evidenceDir: state.evidenceDir,
  };
  console.log(JSON.stringify(report, null, 2));
  if (!report.ok) process.exit(1);
}

async function main() {
  const { command, opts } = parseArgs(process.argv.slice(2));
  switch (command) {
    case 'launch':
      await cmdLaunch(opts);
      break;
    case 'doctor':
      await cmdDoctor(opts);
      break;
    case 'drive':
      await cmdDrive(opts);
      break;
    case 'cleanup':
      await cmdCleanup(opts);
      break;
    default:
      throw new Error('Usage: verify-her.mjs <launch|doctor|drive|cleanup> [options]');
  }
}

main().catch((err) => {
  console.error(err instanceof Error ? err.message : String(err));
  process.exit(1);
});
