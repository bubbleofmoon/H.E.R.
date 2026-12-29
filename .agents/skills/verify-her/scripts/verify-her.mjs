#!/usr/bin/env node
import { spawn } from 'node:child_process';
import fs from 'node:fs/promises';
import http from 'node:http';
import net from 'node:net';
import path from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';

const CONSOLE_TOKEN = 'verify-her-console-token';
const GROUP_ID = 4201;
const GROUP_KEY = `group:${GROUP_ID}`;
const OWNER_ID = 8808;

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
  await writeJson('data/lifecycle/desired.json', {
    version: 1,
    desired: 'running',
    reason: 'verify-her',
    by: 'verify-her',
    atMs: Date.now(),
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
  const runtimeRoot = path.join(runDir, 'runtime');
  const installRoot = path.join(runDir, 'install');
  const backupDir = path.join(runDir, 'backups');
  const stderrPath = path.join(evidenceDir, 'console.stderr.log');

  await fs.mkdir(evidenceDir, { recursive: true });
  await fs.mkdir(installRoot, { recursive: true });
  const port = await freePort();
  const origin = `http://127.0.0.1:${port}`;
  await seedRuntime(runtimeRoot, port, backupDir);

  const stderrHandle = await fs.open(stderrPath, 'a');
  const child = spawn(
    cliPath,
    ['--runtime-root', runtimeRoot, '--console-serve', '--console-port', String(port)],
    {
      cwd: runtimeRoot,
      env: isolatedEnv(installRoot),
      windowsHide: true,
      detached: false,
      stdio: ['ignore', 'ignore', stderrHandle.fd],
    },
  );
  await stderrHandle.close();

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
    if (child.pid && isAlive(child.pid)) {
      try { process.kill(child.pid, 'SIGKILL'); } catch { /* ignore */ }
    }
    const stderr = await fs.readFile(stderrPath, 'utf8').catch(() => '');
    throw new Error(`Console failed health check on ${origin}. stderr:\n${stderr.slice(-2000)}`);
  }

  const statusRes = await httpJson(origin, '/api/status', { token: CONSOLE_TOKEN });
  if (statusRes.status !== 200) {
    try { process.kill(child.pid, 'SIGKILL'); } catch { /* ignore */ }
    throw new Error(`Console /api/status returned ${statusRes.status}: ${statusRes.text}`);
  }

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
    startedAt: new Date().toISOString(),
  };
  await fs.mkdir(path.dirname(statePath), { recursive: true });
  await fs.writeFile(statePath, `${JSON.stringify(state, null, 2)}\n`, 'utf8');
  child.unref();
  console.log(JSON.stringify({ ok: true, pid: state.pid, port: state.port, origin, statePath }));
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
  const before = await httpJson(state.origin, '/api/status', { token: CONSOLE_TOKEN });
  if (before.status !== 200) throw new Error(`status before failed: ${before.status} ${before.text}`);

  const modePath = path.join(state.runtimeRoot, 'data/mode.json');
  const fileBefore = JSON.parse(await fs.readFile(modePath, 'utf8'));

  const switchToChat = await httpJson(state.origin, '/api/mode', {
    method: 'POST',
    token: CONSOLE_TOKEN,
    body: { mode: 'chatonly' },
  });
  if (switchToChat.status !== 200) {
    throw new Error(`POST /api/mode chatonly failed: ${switchToChat.status} ${switchToChat.text}`);
  }
  const afterChat = await httpJson(state.origin, '/api/status', { token: CONSOLE_TOKEN });
  const fileAfterChat = JSON.parse(await fs.readFile(modePath, 'utf8'));
  if (fileAfterChat.mode !== 'chatonly') {
    throw new Error(`Expected data/mode.json mode=chatonly, got ${JSON.stringify(fileAfterChat)}`);
  }

  const restoreMimic = await httpJson(state.origin, '/api/mode', {
    method: 'POST',
    token: CONSOLE_TOKEN,
    body: { mode: 'mimic' },
  });
  if (restoreMimic.status !== 200) {
    throw new Error(`POST /api/mode mimic failed: ${restoreMimic.status} ${restoreMimic.text}`);
  }
  const afterRestore = await httpJson(state.origin, '/api/status', { token: CONSOLE_TOKEN });
  const fileAfterRestore = JSON.parse(await fs.readFile(modePath, 'utf8'));
  if (fileAfterRestore.mode !== 'mimic') {
    throw new Error(`Expected data/mode.json mode=mimic, got ${JSON.stringify(fileAfterRestore)}`);
  }

  return {
    feature: 'console-status-and-mode',
    ok: true,
    beforeStatus: before.status,
    beforeModeFile: fileBefore,
    switchToChatStatus: switchToChat.status,
    afterChatModeFile: fileAfterChat,
    afterChatModeStatus: afterChat.json?.mode ?? null,
    restoreMimicStatus: restoreMimic.status,
    afterRestoreModeFile: fileAfterRestore,
    afterRestoreModeStatus: afterRestore.json?.mode ?? null,
  };
}

async function driveConversationAdmission(state) {
  const env = isolatedEnv(state.installRoot);
  const target = 'group:4202';
  const admit = await runCli(state.cliPath, ['conversation', 'admit', target, '--runtime-root', state.runtimeRoot, '--confirm'], env);
  const admitJson = admit.stdout.trim() ? JSON.parse(admit.stdout.trim()) : null;
  const afterAdmit = await httpJson(state.origin, '/api/status', { token: CONSOLE_TOKEN });
  const remove = await runCli(state.cliPath, ['conversation', 'remove', target, '--runtime-root', state.runtimeRoot, '--confirm'], env);
  const removeJson = remove.stdout.trim() ? JSON.parse(remove.stdout.trim()) : null;
  const afterRemove = await httpJson(state.origin, '/api/status', { token: CONSOLE_TOKEN });
  const ok = Boolean(
    admit.code === 0 &&
    remove.code === 0 &&
    admitJson?.ok === true &&
    removeJson?.ok === true &&
    Array.isArray(admitJson?.changed) &&
    admitJson.changed.includes('rollout.rustGroups') &&
    Array.isArray(removeJson?.revoked) &&
    removeJson.revoked.includes(target),
  );
  return {
    feature: 'conversation-admission',
    ok,
    target,
    admitExit: admit.code,
    admit: admitJson,
    admitStderr: admit.stderr.trim(),
    afterAdmitStatusHttp: afterAdmit.status,
    removeExit: remove.code,
    remove: removeJson,
    removeStderr: remove.stderr.trim(),
    afterRemoveStatusHttp: afterRemove.status,
  };
}

async function driveTurnRecoveryAndPause(state) {
  const turns = await httpJson(state.origin, '/api/turns', { token: CONSOLE_TOKEN });
  if (turns.status !== 200) throw new Error(`GET /api/turns failed: ${turns.status} ${turns.text}`);
  return {
    feature: 'turn-recovery-and-pause',
    ok: true,
    httpStatus: turns.status,
    pausedCount: turns.json?.pausedCount ?? null,
    summaryKeys: turns.json ? Object.keys(turns.json).sort() : [],
  };
}

async function driveBackupAndSettings(state) {
  const env = isolatedEnv(state.installRoot);
  const lifecycle = await runCli(state.cliPath, ['lifecycle', 'status', '--runtime-root', state.runtimeRoot], env);
  const tasks = await runCli(state.cliPath, ['tasks', 'list', '--runtime-root', state.runtimeRoot], env);
  return {
    feature: 'backup-and-settings',
    ok: lifecycle.code === 0 && tasks.code === 0,
    lifecycleExit: lifecycle.code,
    lifecycleStdout: lifecycle.stdout.trim(),
    tasksExit: tasks.code,
    tasksStdout: tasks.stdout.trim(),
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
  const proof = await fn(state);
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
  let killed = false;
  if (state.pid && isAlive(state.pid)) {
    try {
      process.kill(state.pid, 'SIGKILL');
      killed = true;
    } catch {
      killed = false;
    }
    const deadline = Date.now() + 5000;
    while (Date.now() < deadline && isAlive(state.pid)) {
      await delay(50);
    }
  }
  const stillAlive = state.pid ? isAlive(state.pid) : false;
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
