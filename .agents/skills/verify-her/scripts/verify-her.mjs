#!/usr/bin/env node
import { execFileSync, spawn } from 'node:child_process';
import crypto from 'node:crypto';
import fsSync from 'node:fs';
import fs from 'node:fs/promises';
import http from 'node:http';
import net from 'node:net';
import path from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { developmentRoot } from '../../../../scripts/fixture-paths.mjs';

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

function resolveWithExistingAncestor(targetPath) {
  let current = path.resolve(targetPath);
  const missing = [];
  while (true) {
    try {
      const real = fsSync.realpathSync.native(current);
      return missing.length ? path.join(real, ...missing.reverse()) : real;
    } catch {
      const parent = path.dirname(current);
      if (parent === current) {
        return path.resolve(targetPath);
      }
      missing.push(path.basename(current));
      current = parent;
    }
  }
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
    roots.push('C:\\qqbot', 'C:\\qqbot-rust', 'C:\\her-vault', 'C:\\qqbot-archive', 'C:\\qqbot-quarantine');
  } else {
    roots.push('/qqbot', '/opt/qqbot', '/root/her-vault');
  }
  for (const key of ['HER_INSTALL_ROOT', 'HER_RUNTIME_ROOT']) {
    const val = process.env[key];
    if (val && val.trim()) {
      roots.push(path.resolve(val.trim()));
    }
  }
  return roots.map((root) => resolveWithExistingAncestor(root));
}

function assertNotProtected(targetPath, label) {
  const resolved = path.resolve(targetPath);
  const realTarget = resolveWithExistingAncestor(resolved);
  if (realTarget === path.parse(realTarget).root) {
    throw new Error(`Refusing filesystem root as ${label}: ${realTarget}`);
  }
  for (const root of protectedRoots()) {
    if (pathsOverlap(resolved, root) || pathsOverlap(realTarget, root)) {
      throw new Error(`Refusing protected path overlap for ${label} (${realTarget} vs ${root})`);
    }
  }
  return realTarget;
}

function assertSafePaths(runDir, evidenceDir, statePath, cliPath) {
  const safeRun = assertNotProtected(runDir, '--run-dir');
  const safeEvidence = assertNotProtected(evidenceDir, '--evidence-dir');
  if (pathsOverlap(safeRun, safeEvidence)) {
    throw new Error(`Refusing overlapping --run-dir (${safeRun}) and --evidence-dir (${safeEvidence})`);
  }
  const safeState = assertNotProtected(statePath, '--state');
  const reservedNames = new Set([
    OWNER_MARKER.toLowerCase(),
    'console.stderr.log',
    'proof.json',
    'console-status-and-mode',
    'conversation-admission',
    'turn-recovery-and-pause',
    'backup-and-settings',
  ]);
  const stateDir = normPath(path.dirname(safeState));
  const stateBase = path.basename(safeState).toLowerCase();
  const inDirectRun = stateDir === normPath(safeRun);
  const inDirectEvidence = stateDir === normPath(safeEvidence);
  if ((!inDirectRun && !inDirectEvidence) || reservedNames.has(stateBase)) {
    throw new Error(`Refusing --state outside dedicated file directly in --run-dir or --evidence-dir: ${safeState}`);
  }
  // Enforce the repository Rust development-root boundary before any write or removal.
  developmentRoot(safeRun, cliPath);
  developmentRoot(safeEvidence, cliPath);
  return { safeRun, safeEvidence, safeState };
}

function assertLoopbackOrigin(origin) {
  const url = new URL(origin);
  if (url.protocol !== 'http:' || url.hostname !== '127.0.0.1' || !url.port) {
    throw new Error(`Refusing non-loopback origin: ${origin}`);
  }
  return url;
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

function reservePort() {
  return new Promise((resolve, reject) => {
    const srv = net.createServer();
    srv.once('error', reject);
    srv.listen(0, '127.0.0.1', () => {
      const addr = srv.address();
      const port = typeof addr === 'object' && addr ? addr.port : 0;
      resolve({
        port,
        release: () => new Promise((res) => srv.close(() => res())),
      });
    });
  });
}

function httpJson(origin, route, { method = 'GET', token = null, body = null } = {}) {
  const base = assertLoopbackOrigin(origin);
  const url = new URL(route, base);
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
  if (!Number.isInteger(pid) || pid <= 0) return false;
  try {
    process.kill(pid, 0);
    return true;
  } catch {
    return false;
  }
}

async function waitForExit(pid, timeoutMs = 5000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline && isAlive(pid)) {
    await delay(50);
  }
  return !isAlive(pid);
}

function killVerifiedPid(pid, expectedStart) {
  if (!pid || !isAlive(pid)) return { killed: false, reason: 'not-alive' };
  if (!expectedStart) {
    throw new Error(`Refusing to terminate PID ${pid}: missing recorded creation time`);
  }
  const actualStart = processStartId(pid);
  if (!actualStart || actualStart !== expectedStart) {
    throw new Error(`Refusing to terminate PID ${pid}: creation time mismatch`);
  }
  process.kill(pid, 'SIGKILL');
  return { killed: true, reason: 'verified-start' };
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

async function stopOwnedChildAndRollbackRunDir(child, recordedStart, runDir, ownedCreated) {
  if (child && child.exitCode === null && child.pid) {
    if (!recordedStart) {
      throw new Error(`Refusing to terminate PID ${child.pid} without recorded creation time; leaving ${runDir} intact`);
    }
    killVerifiedPid(child.pid, recordedStart);
    const exited = await waitForExit(child.pid, 5000);
    if (!exited) {
      throw new Error(`Owned child PID ${child.pid} did not exit within 5s; leaving ${runDir} intact`);
    }
  }
  if (ownedCreated) {
    await fs.rm(runDir, { recursive: true, force: true });
  }
}

async function cmdLaunch(opts) {
  const cliPath = path.resolve(required(opts, 'cli'));
  const rawRunDir = path.resolve(required(opts, 'run-dir'));
  const rawEvidenceDir = path.resolve(required(opts, 'evidence-dir'));
  const defaultState = path.join(rawRunDir, 'verify-her-state.json');
  const rawStatePath = opts.state && opts.state !== true ? path.resolve(String(opts.state)) : defaultState;

  const { safeRun: runDir, safeEvidence: evidenceDir, safeState: statePath } = assertSafePaths(
    rawRunDir,
    rawEvidenceDir,
    rawStatePath,
    cliPath,
  );
  await ensureFreshRunDir(runDir);

  const runtimeRoot = path.join(runDir, 'runtime');
  const installRoot = path.join(runDir, 'install');
  const backupDir = path.join(runDir, 'backups');
  const stderrPath = path.join(evidenceDir, 'console.stderr.log');
  const markerPath = path.join(runDir, OWNER_MARKER);
  const runToken = crypto.randomUUID();
  const ownedCreated = true;

  let activeChild = null;
  let activeStart = null;
  try {
    await fs.mkdir(evidenceDir, { recursive: true });
    await fs.mkdir(installRoot, { recursive: true });
    await fs.writeFile(
      markerPath,
      `${JSON.stringify({ marker: OWNER_MARKER_TAG, runToken, runDir, evidenceDir, createdAt: new Date().toISOString() }, null, 2)}\n`,
      'utf8',
    );

    let lastErr = null;
    for (let attempt = 1; attempt <= 3; attempt += 1) {
      const reservation = await reservePort();
      const port = reservation.port;
      const origin = `http://127.0.0.1:${port}`;
      let spawnError = null;
      let child = null;
      let recordedStart = null;
      try {
        await seedRuntime(runtimeRoot, port, backupDir);
        const stderrHandle = await fs.open(stderrPath, 'a');
        try {
          await reservation.release();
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
          child.once('error', (err) => { spawnError = err; });
        } finally {
          await stderrHandle.close();
        }
        activeChild = child;
        if (child.pid) {
          recordedStart = processStartId(child.pid);
          activeStart = recordedStart;
        }
        const deadline = Date.now() + 10000;
        let health = null;
        while (Date.now() < deadline && child.exitCode === null && !spawnError) {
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
        if (spawnError) {
          throw new Error(`Console failed to spawn: ${spawnError.message}`);
        }
        if (!health) {
          const stderr = await fs.readFile(stderrPath, 'utf8').catch(() => '');
          throw new Error(`Console failed health check on ${origin} (attempt ${attempt}/3). stderr:\n${stderr.slice(-2000)}`);
        }
        const statusRes = await httpJson(origin, '/api/status', { token: CONSOLE_TOKEN });
        if (statusRes.status !== 200) {
          throw new Error(`Console /api/status returned ${statusRes.status}: ${statusRes.text}`);
        }
        if (!recordedStart) {
          recordedStart = processStartId(child.pid);
          activeStart = recordedStart;
        }
        if (!recordedStart) {
          throw new Error(`Could not record process creation time for PID ${child.pid}`);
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
          runToken,
          markerPath,
          processStart: recordedStart,
          startedAt: new Date().toISOString(),
        };
        await fs.mkdir(path.dirname(statePath), { recursive: true });
        await fs.writeFile(statePath, `${JSON.stringify(state, null, 2)}\n`, 'utf8');
        child.unref();
        console.log(JSON.stringify({ ok: true, pid: state.pid, port: state.port, origin, statePath }));
        return;
      } catch (err) {
        lastErr = err;
        await reservation.release().catch(() => {});
        await stopOwnedChildAndRollbackRunDir(child, recordedStart, runDir, false);
        activeChild = null;
        activeStart = null;
      }
    }
    throw lastErr ?? new Error('Console failed to launch after 3 attempts');
  } catch (err) {
    await stopOwnedChildAndRollbackRunDir(activeChild, activeStart, runDir, ownedCreated);
    throw err;
  }
}

async function readState(opts) {
  const statePath = path.resolve(required(opts, 'state'));
  const raw = await fs.readFile(statePath, 'utf8');
  return JSON.parse(raw);
}

async function verifyOwnedRuntime(state, { requireAlive = true, requireHealth = requireAlive } = {}) {
  if (!state?.runDir || !state?.evidenceDir || !state?.runToken || !state?.origin || !state?.cliPath) {
    throw new Error('Invalid state file: missing required ownership metadata');
  }
  const safeRun = assertNotProtected(state.runDir, 'state.runDir');
  const safeEvidence = assertNotProtected(state.evidenceDir, 'state.evidenceDir');
  if (pathsOverlap(safeRun, safeEvidence)) {
    throw new Error('Refusing overlapping state.runDir and state.evidenceDir');
  }
  developmentRoot(safeRun, state.cliPath);
  developmentRoot(safeEvidence, state.cliPath);
  assertLoopbackOrigin(state.origin);

  const expectedRuntimeRoot = path.join(safeRun, 'runtime');
  const expectedInstallRoot = path.join(safeRun, 'install');
  const expectedBackupDir = path.join(safeRun, 'backups');
  if (
    normPath(state.runtimeRoot ?? '') !== normPath(expectedRuntimeRoot) ||
    normPath(state.installRoot ?? '') !== normPath(expectedInstallRoot) ||
    normPath(state.backupDir ?? '') !== normPath(expectedBackupDir)
  ) {
    throw new Error('Refusing runtime: derived paths do not match state.runDir');
  }

  const markerPath = path.join(safeRun, OWNER_MARKER);
  let marker;
  try {
    marker = JSON.parse(await fs.readFile(markerPath, 'utf8'));
  } catch {
    throw new Error(`Refusing runtime: missing or invalid ownership marker at ${markerPath}`);
  }
  if (
    marker?.marker !== OWNER_MARKER_TAG ||
    marker?.runToken !== state.runToken ||
    normPath(marker?.runDir ?? '') !== normPath(safeRun) ||
    normPath(marker?.evidenceDir ?? '') !== normPath(safeEvidence)
  ) {
    throw new Error(`Refusing runtime: ownership marker mismatch at ${markerPath}`);
  }

  const alive = isAlive(state.pid);
  if (requireAlive && !alive) {
    throw new Error(`Refusing runtime: PID ${state.pid} is not alive`);
  }
  if (alive) {
    if (!state.processStart) {
      throw new Error(`Refusing runtime: missing recorded processStart for live PID ${state.pid}`);
    }
    const currentStart = processStartId(state.pid);
    if (!currentStart || currentStart !== state.processStart) {
      throw new Error(`Refusing runtime: live PID ${state.pid} creation time mismatch`);
    }
    if (requireHealth) {
      const health = await httpJson(state.origin, '/api/health').catch(() => null);
      const healthOk = Boolean(
        health?.status === 200 &&
        health.json?.ok === true &&
        health.json.pid === state.pid &&
        health.json.port === state.port,
      );
      if (!healthOk) {
        throw new Error(`Refusing runtime: /api/health identity mismatch on ${state.origin}`);
      }
    }
  }
  return { alive, safeRun, safeEvidence };
}

async function cmdDoctor(opts) {
  const state = await readState(opts);
  const { alive } = await verifyOwnedRuntime(state, { requireAlive: true });
  const status = await httpJson(state.origin, '/api/status', { token: CONSOLE_TOKEN });
  const rootExists = await fs.stat(state.runtimeRoot).then((s) => s.isDirectory(), () => false);
  const ok = Boolean(alive && rootExists && status.status === 200);
  const report = {
    ok,
    pid: state.pid,
    alive,
    rootExists,
    statusHttp: status.status,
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
    restoreError: null,
    error: null,
  };
  if (before.status !== 200) {
    result.error = `status before failed: ${before.status}`;
    return result;
  }
  if (before.json?.mode !== 'mimic' || fileBefore?.mode !== 'mimic') {
    result.error = `expected initial mimic mode (status=${before.json?.mode}, file=${fileBefore?.mode})`;
    return result;
  }

  let attemptedSwitch = false;
  try {
    attemptedSwitch = true;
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
  } catch (err) {
    result.error = err instanceof Error ? err.message : String(err);
  } finally {
    if (attemptedSwitch) {
      try {
        const restoreMimic = await httpJson(state.origin, '/api/mode', {
          method: 'POST',
          token: CONSOLE_TOKEN,
          body: { mode: 'mimic' },
        });
        result.restoreMimicStatus = restoreMimic.status;
        const afterRestore = await httpJson(state.origin, '/api/status', { token: CONSOLE_TOKEN });
        const fileAfterRestore = await readModeFile();
        result.afterRestoreHttp = afterRestore.status;
        result.afterRestoreModeFile = fileAfterRestore;
        result.afterRestoreModeStatus = afterRestore.json?.mode ?? null;
        if (restoreMimic.status !== 200 || afterRestore.json?.mode !== 'mimic' || fileAfterRestore?.mode !== 'mimic') {
          result.restoreError = `failed to restore mimic (http=${restoreMimic.status})`;
        }
      } catch (restoreErr) {
        result.restoreError = restoreErr instanceof Error ? restoreErr.message : String(restoreErr);
      }
    }
  }

  result.ok = Boolean(
    !result.error &&
    !result.restoreError &&
    result.afterChatHttp === 200 &&
    result.afterChatModeStatus === 'chatonly' &&
    result.afterChatModeFile?.mode === 'chatonly' &&
    result.afterRestoreHttp === 200 &&
    result.afterRestoreModeStatus === 'mimic' &&
    result.afterRestoreModeFile?.mode === 'mimic',
  );
  if (!result.ok && !result.error) {
    result.error = result.restoreError ?? 'Mode transition mismatch between /api/status and data/mode.json';
  }
  return result;
}

function readSettingsLists(settingsJson) {
  if (!settingsJson || settingsJson.storeError) {
    return { allowGroups: null, rustGroups: null, storeError: settingsJson?.storeError ?? 'missing settings response' };
  }
  if (!Array.isArray(settingsJson.settings)) {
    return { allowGroups: null, rustGroups: null, storeError: 'settings field is not an array' };
  }
  const byKey = new Map();
  for (const row of settingsJson.settings) {
    if (row && typeof row.key === 'string') {
      byKey.set(row.key, row.value);
    }
  }
  const allowGroups = byKey.get('allow.groups');
  const rustGroups = byKey.get('rollout.rustGroups');
  return {
    allowGroups: Array.isArray(allowGroups) ? allowGroups.map(String) : null,
    rustGroups: Array.isArray(rustGroups) ? rustGroups.map(String) : null,
    storeError: null,
  };
}

async function driveConversationAdmission(state) {
  const env = isolatedEnv(state.installRoot);
  const target = 'group:4202';
  const targetId = '4202';
  const getSettings = () => httpJson(state.origin, '/api/settings', { token: CONSOLE_TOKEN });

  const beforeSettings = await getSettings();
  const beforeLists = readSettingsLists(beforeSettings.json);
  if (
    beforeSettings.status !== 200 ||
    beforeLists.storeError ||
    !Array.isArray(beforeLists.allowGroups) ||
    !Array.isArray(beforeLists.rustGroups) ||
    beforeLists.allowGroups.includes(targetId) ||
    beforeLists.rustGroups.includes(target)
  ) {
    let reason;
    if (beforeSettings.status !== 200) {
      reason = `GET /api/settings returned HTTP ${beforeSettings.status} before admission`;
    } else if (beforeLists.storeError) {
      reason = `settings store error before admission: ${beforeLists.storeError}`;
    } else if (!Array.isArray(beforeLists.allowGroups) || !Array.isArray(beforeLists.rustGroups)) {
      reason = 'malformed allow.groups or rollout.rustGroups before admission';
    } else {
      reason = `target ${target} already present before admission`;
    }
    return {
      feature: 'conversation-admission',
      ok: false,
      target,
      beforeSettingsHttp: beforeSettings.status,
      beforeLists,
      error: reason,
    };
  }
  let admitted = false;
  let admit = null;
  let admitParsed = { parsed: null, parseError: null };
  let afterAdmit = null;
  let afterAdmitSettings = null;
  let afterAdmitLists = null;
  let remove = null;
  let removeParsed = { parsed: null, parseError: null };
  let afterRemove = null;
  let afterRemoveSettings = null;
  let afterRemoveLists = null;
  let error = null;
  let restoreError = null;

  try {
    admit = await runCli(state.cliPath, ['conversation', 'admit', target, '--runtime-root', state.runtimeRoot, '--confirm'], env);
    admitParsed = parseLastJsonLine(admit.stdout);
    admitted = admit.code === 0 && admitParsed.parsed?.ok === true;
    afterAdmit = await httpJson(state.origin, '/api/status', { token: CONSOLE_TOKEN });
    afterAdmitSettings = await getSettings();
    afterAdmitLists = readSettingsLists(afterAdmitSettings.json);
  } catch (err) {
    error = err instanceof Error ? err.message : String(err);
  } finally {
    if (admitted) {
      try {
        remove = await runCli(state.cliPath, ['conversation', 'remove', target, '--runtime-root', state.runtimeRoot, '--confirm'], env);
        removeParsed = parseLastJsonLine(remove.stdout);
        afterRemove = await httpJson(state.origin, '/api/status', { token: CONSOLE_TOKEN });
        afterRemoveSettings = await getSettings();
        afterRemoveLists = readSettingsLists(afterRemoveSettings.json);
        if (remove.code !== 0 || removeParsed.parsed?.ok !== true) {
          restoreError = `conversation remove failed (exit=${remove.code})`;
        }
      } catch (rmErr) {
        restoreError = rmErr instanceof Error ? rmErr.message : String(rmErr);
      }
    }
  }

  const admitJson = admitParsed.parsed;
  const removeJson = removeParsed.parsed;
  const ok = Boolean(
    !error &&
    !restoreError &&
    beforeSettings.status === 200 &&
    afterAdmitSettings?.status === 200 &&
    afterRemoveSettings?.status === 200 &&
    admit?.code === 0 &&
    remove?.code === 0 &&
    !admitParsed.parseError &&
    !removeParsed.parseError &&
    admitJson?.ok === true &&
    removeJson?.ok === true &&
    Array.isArray(admitJson?.changed) &&
    admitJson.changed.includes('rollout.rustGroups') &&
    Array.isArray(removeJson?.revoked) &&
    removeJson.revoked.includes(target) &&
    afterAdmit?.status === 200 &&
    afterRemove?.status === 200 &&
    Array.isArray(beforeLists.allowGroups) &&
    !beforeLists.allowGroups.includes(targetId) &&
    Array.isArray(beforeLists.rustGroups) &&
    !beforeLists.rustGroups.includes(target) &&
    Array.isArray(afterAdmitLists?.allowGroups) &&
    afterAdmitLists.allowGroups.includes(targetId) &&
    Array.isArray(afterAdmitLists?.rustGroups) &&
    afterAdmitLists.rustGroups.includes(target) &&
    Array.isArray(afterRemoveLists?.allowGroups) &&
    !afterRemoveLists.allowGroups.includes(targetId) &&
    Array.isArray(afterRemoveLists?.rustGroups) &&
    !afterRemoveLists.rustGroups.includes(target),
  );
  return {
    feature: 'conversation-admission',
    ok,
    target,
    beforeLists,
    afterAdmitLists,
    afterRemoveLists,
    admitExit: admit?.code ?? null,
    admit: admitJson,
    admitParseError: admitParsed.parseError,
    admitStderr: admit?.stderr.trim() ?? '',
    afterAdmitStatusHttp: afterAdmit?.status ?? null,
    removeExit: remove?.code ?? null,
    remove: removeJson,
    removeParseError: removeParsed.parseError,
    removeStderr: remove?.stderr.trim() ?? '',
    afterRemoveStatusHttp: afterRemove?.status ?? null,
    error,
    restoreError,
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
    Array.isArray(turns.json.paused) &&
    turns.json.pausedCount === turns.json.paused.length,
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
  const lifecycleOk = lifecycle.code === 0 && /desired|running|state/i.test(lifecycleStdout);
  const tasksOk = tasks.code === 0 && /task|backup|digest|none|no\s+tasks|\[\]/i.test(tasksStdout);
  const ok = Boolean(lifecycleOk && tasksOk);
  return {
    feature: 'backup-and-settings',
    ok,
    lifecycleExit: lifecycle.code,
    lifecycleStdout,
    tasksExit: tasks.code,
    tasksStdout,
    error: ok ? null : 'lifecycle status or tasks list failed or lacked expected structured state',
  };
}

async function cmdDrive(opts) {
  const state = await readState(opts);
  await verifyOwnedRuntime(state, { requireAlive: true });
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
  const { alive, safeRun, safeEvidence } = await verifyOwnedRuntime(state, { requireAlive: false, requireHealth: false });

  let killed = false;
  if (alive) {
    const res = killVerifiedPid(state.pid, state.processStart);
    killed = res.killed;
    await waitForExit(state.pid, 5000);
  }
  const stillAlive = state.pid ? isAlive(state.pid) : false;
  if (stillAlive) {
    throw new Error(`Refusing to remove ${safeRun}: PID ${state.pid} is still alive`);
  }
  await fs.rm(safeRun, { recursive: true, force: true });
  const evidenceExists = await fs.stat(safeEvidence).then((s) => s.isDirectory(), () => false);
  const report = {
    ok: !stillAlive && evidenceExists,
    pid: state.pid,
    killed,
    stillAlive,
    runDirRemoved: !(await fs.stat(safeRun).then(() => true, () => false)),
    evidenceDirPreserved: evidenceExists,
    evidenceDir: safeEvidence,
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
