import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import { once } from 'node:events';
import fs from 'node:fs/promises';
import { createServer, request as httpRequest } from 'node:http';
import { createServer as reserveSocket } from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { DatabaseSync } from 'node:sqlite';
import { setTimeout as delay } from 'node:timers/promises';
import { developmentRoot } from '../../../scripts/fixture-paths.mjs';
import { startFakeWorld } from '../fixtures/fake-world.mjs';
import { baseConfig, baseSocial, CONSOLE_TOKEN, convRecord, GROUP2_KEY, GROUP_KEY, TOKENS, onebotResponder } from '../fixtures/rust-world.mjs';

function uiOnebotResponder(action, params) {
  if (action === 'fetch_custom_face_detail') {
    return {
      status: 'ok', retcode: 0,
      data: [{
        emoji_id: 'fixture-sticker',
        url: 'https://fixture.invalid/sticker.png',
        desc: '测试贴纸',
      }],
    };
  }
  if (action === 'modify_custom_face') return { status: 'ok', retcode: 0, data: null };
  return onebotResponder(action, params);
}

function silentWavBuffer() {
  const dataBytes = 1600;
  const buf = Buffer.alloc(44 + dataBytes);
  buf.write('RIFF', 0);
  buf.writeUInt32LE(36 + dataBytes, 4);
  buf.write('WAVEfmt ', 8);
  buf.writeUInt32LE(16, 16);
  buf.writeUInt16LE(1, 20);
  buf.writeUInt16LE(1, 22);
  buf.writeUInt32LE(8000, 24);
  buf.writeUInt32LE(16000, 28);
  buf.writeUInt16LE(2, 32);
  buf.writeUInt16LE(16, 34);
  buf.write('data', 36);
  buf.writeUInt32LE(dataBytes, 40);
  return buf;
}

export { CONSOLE_TOKEN, GROUP2_KEY, GROUP_KEY };

async function releaseFixtureTrust() {
  const keys = await Promise.all(['primary', 'backup'].map(async name => {
    const key = new URL(`../fixtures/release-signing/${name}.pub`, import.meta.url);
    return (await fs.readFile(key, 'utf8')).trim();
  }));
  // Match the empty install root's bootstrap stamp in a release-test-keys build.
  return createHash('sha256').update(keys.join('\n')).digest('hex');
}

async function listen(server) {
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  return server.address().port;
}

function close(server) {
  return new Promise((resolve, reject) => server.close(error => error ? reject(error) : resolve()));
}

async function startConsole(root, cli, env, configurePort) {
  const attempts = [];
  const triedPorts = new Set();
  for (let attempt = 0; attempt < 3; attempt++) {
    let reservation, port;
    const repeated = [];
    try {
      do {
        reservation = reserveSocket();
        port = await listen(reservation);
        if (triedPorts.has(port)) repeated.push(reservation);
      } while (triedPorts.has(port));
    } finally {
      await Promise.all(repeated.map(close));
    }
    triedPorts.add(port);
    const origin = `http://127.0.0.1:${port}`;
    try {
      await configurePort(port);
    } finally {
      await close(reservation);
    }

    const child = spawn(cli, ['--runtime-root', root, '--console-serve', '--console-port', String(port)],
      { cwd: root, env, windowsHide: true, stdio: ['ignore', 'ignore', 'pipe'] });
    let stderr = '';
    child.stderr.setEncoding('utf8').on('data', chunk => { stderr = (stderr + chunk).slice(-4000); });
    const exited = new Promise(resolve => {
      child.once('close', resolve);
      child.once('error', error => { stderr += String(error); });
    });
    const stop = async () => {
      child.kill('SIGKILL');
      await exited;
    };
    let ready = false;
    try {
      const deadline = Date.now() + 7000;
      while (child.pid && child.exitCode === null && Date.now() < deadline) {
        const health = await fetch(origin + '/api/health', {
          signal: AbortSignal.timeout(400), redirect: 'error',
        }).then(async response => response.status === 200 ? response.json() : null).catch(() => null);
        if (health?.ok && health.pid === child.pid && health.port === port) {
          ready = true;
          return { origin, stop };
        }
        await delay(100);
      }
    } finally {
      if (!ready) await stop();
    }
    attempts.push(`port ${port}, exit ${child.exitCode}: ${stderr}`);
  }
  throw Error('Fixture console never reported its own PID and port\n' + attempts.join('\n'));
}

export async function withFixture(cli, action) {
  const parent = await fs.realpath(os.tmpdir());
  developmentRoot(parent, cli);
  const workspace = await fs.mkdtemp(path.join(parent, 'her-console-ui-'));
  const root = path.join(workspace, 'runtime');
  const home = path.join(workspace, 'profile');
  let world, feed, console;
  try {
    developmentRoot(root, cli);
    for (const dir of [
      'config', 'data/lifecycle', 'resources/audio', 'user/dsh',
    ]) {
      await fs.mkdir(path.join(root, dir), { recursive: true });
    }
    for (const dir of ['Roaming', 'Local', 'tmp']) {
      await fs.mkdir(path.join(home, dir), { recursive: true });
    }
    world = await startFakeWorld({
      scenario: {
        selfId: 401, inbound: [], onebotResponder: uiOnebotResponder,
      },
    });
    let feedUrl;
    feed = createServer((request, response) => {
      response.writeHead(200, { 'content-type': 'application/json' });
      if (request.url?.startsWith('/snowluma')) {
        response.end(JSON.stringify([{
          tag_name: 'v2.4.2',
          draft: false,
          prerelease: false,
          assets: [{
            name: 'SnowLuma-v2.4.2-win-x64.zip',
            browser_download_url: `${feedUrl}/SnowLuma-v2.4.2-win-x64.zip`,
            digest: `sha256:${'a'.repeat(64)}`,
          }],
        }]));
        return;
      }
      response.end(JSON.stringify([]));
    });
    feedUrl = `http://127.0.0.1:${await listen(feed)}`;
    const write = (file, value) => fs.writeFile(path.join(root, file), JSON.stringify(value));
    const config = baseConfig(world, {
      consoleToken: CONSOLE_TOKEN,
      rollout: { enabled: true, rustGroups: [GROUP_KEY, GROUP2_KEY] },
      snowluma: { httpUrl: world.onebot, wsUrl: world.onebotWs },
      socialV2: { ...baseSocial(), sticker: { enabled: true }, voice: { enabled: true, dir: 'audio' } },
      update: { policy: 'notify', feedUrl },
      dependencies: { snowluma: { feedUrl: `${feedUrl}/snowluma`, version: '2.4.1' } },
      harness: { routes: [{ id: 'first', model: 'fixture' }, { id: 'second', model: 'fixture' }] },
      backup: { dir: path.join(workspace, 'backups') },
      time: { zone: 'UTC' },
    });
    await write('dependencies.json', { model: world.model, onebot: world.onebot, onebot_ws: world.onebotWs });
    await write('data/mode.json', { mode: 'reserved2' });
    await write('data/initial-prompts.json', {
      [GROUP_KEY]: { text: 'Seeded fixture prompt', createdAt: 1, updatedAt: 1 },
    });
    await write('data/persona-suggestions.json', {
      format: 1,
      nextId: 3,
      autoPaused: {
        p1: { paused: true, reason: 'weeklyLimit', detail: 'fixture paused', pausedAt: 1 },
      },
      suggestions: [
        {
          id: 'ps1',
          personaId: 'p1',
          personaName: 'Fixture persona v2',
          conversation: GROUP_KEY,
          // The approval walk renames the persona and applies its edit rules first.
          baseVersion: 4,
          part: 'notes',
          proposedText: 'Fixture suggestion note.',
          reason: 'Fixture seeded suggestion 1',
          evidenceMessageIds: ['7001'],
          patch: { notes: 'Fixture suggestion note.' },
          status: 'pending',
          mode: 'manual',
          createdAt: 1,
        },
        {
          id: 'ps2',
          personaId: 'p1',
          personaName: 'Fixture persona v2',
          conversation: GROUP_KEY,
          baseVersion: 2,
          part: 'notes',
          proposedText: 'Fixture rejected suggestion note.',
          reason: 'Fixture seeded suggestion 2',
          evidenceMessageIds: ['7002'],
          patch: { notes: 'Fixture rejected suggestion note.' },
          status: 'pending',
          mode: 'manual',
          createdAt: 2,
        },
      ],
    });
    await write('data/releases.json', {
      version: 3, trust: await releaseFixtureTrust(), feedUrl, available: { tag: 'v99.0.0', assets: [] },
    });
    await write('data/social-v2.json', { conversations: {
      [GROUP_KEY]: convRecord(GROUP_KEY, {
        wakeWordLog: [{ id: 1, at: 1, by: 'her', added: { keywords: [], dropNames: [] },
          removed: { keywords: ['fixture'], dropNames: [] } }],
      }),
      [GROUP2_KEY]: convRecord(GROUP2_KEY),
    } });
    await write('data/stickers.json', [{
      id: 'fixture-sticker', resId: 'fixture-sticker', url: 'https://fixture.invalid/sticker.png',
      desc: '测试贴纸', localNote: '测试备注', tags: ['可爱'], usage: '测试', source: 'qq', useCount: 1,
    }]);
    await fs.writeFile(
      path.join(root, 'data/token-usage.jsonl'),
      `${JSON.stringify({
        k: 'turn', key: GROUP_KEY, t: Date.now(), sid: 'fixture-session', turn: 1, step: 1, retry: 0, seq: 1,
        b: { cacheMiss: 100, output: 50 }, model: 'fixture', provider: 'fixture',
      })}\n`,
    );
    const memorySchema = await fs.readFile(new URL('../../../her-memory/spec/memory-schema.sql', import.meta.url), 'utf8');
    const memory = new DatabaseSync(path.join(root, 'data/memory.db'));
    try {
      memory.exec(memorySchema);
      memory.prepare(
        "INSERT INTO memory (id, owner_type, owner_id, scope, kind, subject, content, tags, source, created_at) VALUES (1, 'session', ?, 'group', 'fact', 'fixture', 'Fixture seeded memory', 'fixture', 'manual', 1)",
      ).run(GROUP_KEY);
      memory.exec(`
        CREATE TABLE IF NOT EXISTS impression_cards (
          id INTEGER PRIMARY KEY, person_id TEXT NOT NULL, scope TEXT NOT NULL,
          active_version INTEGER, pending_version INTEGER, updated_at INTEGER NOT NULL,
          UNIQUE(person_id, scope)
        );
        CREATE TABLE IF NOT EXISTS impression_card_versions (
          id INTEGER PRIMARY KEY, card_id INTEGER NOT NULL REFERENCES impression_cards(id),
          version INTEGER NOT NULL, summary TEXT NOT NULL,
          provenance TEXT NOT NULL CHECK(provenance IN ('inference','owner_fact')),
          status TEXT NOT NULL CHECK(status IN ('active','pending','superseded')),
          created_at INTEGER NOT NULL, source_run TEXT, UNIQUE(card_id, version)
        );
        CREATE TABLE IF NOT EXISTS impression_card_evidence (
          id INTEGER PRIMARY KEY, card_version_id INTEGER NOT NULL REFERENCES impression_card_versions(id),
          conversation TEXT NOT NULL, scope TEXT NOT NULL, message_seq INTEGER,
          quote TEXT NOT NULL, owner_fact INTEGER NOT NULL DEFAULT 0, superseded_by INTEGER,
          created_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS digest_token_usage (
          day TEXT PRIMARY KEY, tokens_used INTEGER NOT NULL, updated_at INTEGER NOT NULL
        );
      `);
      memory.prepare(
        "INSERT INTO impression_cards (id, person_id, scope, active_version, pending_version, updated_at) VALUES (1, '5001', ?, 1, 2, 2000)",
      ).run(GROUP_KEY);
      memory.prepare(
        "INSERT INTO impression_card_versions (id, card_id, version, summary, provenance, status, created_at, source_run) VALUES (1, 1, 1, 'Fixture seeded impression card', 'inference', 'active', 1000, 'digest:fixture')",
      ).run();
      memory.prepare(
        "INSERT INTO impression_card_evidence (id, card_version_id, conversation, scope, message_seq, quote, owner_fact, superseded_by, created_at) VALUES (1, 1, ?, 'group', 1, 'Fixture seeded quote', 0, NULL, 1000)",
      ).run(GROUP_KEY);
      memory.prepare(
        "INSERT INTO impression_card_versions (id, card_id, version, summary, provenance, status, created_at, source_run) VALUES (2, 1, 2, 'Fixture pending impression update', 'inference', 'pending', 2000, 'digest:fixture-pending')",
      ).run();
      memory.prepare(
        "INSERT INTO impression_card_evidence (id, card_version_id, conversation, scope, message_seq, quote, owner_fact, superseded_by, created_at) VALUES (2, 2, ?, 'group', 2, 'Fixture pending quote', 0, NULL, 2000)",
      ).run(GROUP_KEY);
      memory.prepare(
        "INSERT INTO impression_cards (id, person_id, scope, active_version, pending_version, updated_at) VALUES (2, '5002', ?, 1, 2, 2000)",
      ).run(GROUP_KEY);
      memory.prepare(
        "INSERT INTO impression_card_versions (id, card_id, version, summary, provenance, status, created_at, source_run) VALUES (3, 2, 1, 'Fixture seeded card two', 'inference', 'active', 1000, 'digest:fixture')",
      ).run();
      memory.prepare(
        "INSERT INTO impression_card_versions (id, card_id, version, summary, provenance, status, created_at, source_run) VALUES (4, 2, 2, 'Fixture rejected impression update', 'inference', 'pending', 2000, 'digest:fixture-reject')",
      ).run();
    } finally {
      memory.close();
    }
    await write('data/schedule.json', {
      version: 1,
      items: [],
      systemPaused: [],
      timerCancels: [],
      history: [],
      pendingApprovals: [
        {
          id: 'appr-fixture-approve',
          kind: 'create',
          conversation: GROUP_KEY,
          text: 'Fixture group approval approve',
          at: Date.now() + 3600_000,
          repeat: { kind: 'once' },
          createdAt: 1000,
        },
        {
          id: 'appr-fixture-deny',
          kind: 'create',
          conversation: GROUP_KEY,
          text: 'Fixture group approval deny',
          at: Date.now() + 7200_000,
          repeat: { kind: 'once' },
          createdAt: 1001,
        },
      ],
    });
    const inboundDb = new DatabaseSync(path.join(root, 'data/inbound.db'));
    try {
      inboundDb.exec(`
        CREATE TABLE IF NOT EXISTS inbound_events (seq INTEGER PRIMARY KEY AUTOINCREMENT, event_key TEXT NOT NULL UNIQUE, conversation TEXT NOT NULL, origin TEXT NOT NULL, stage TEXT NOT NULL, received_ms INTEGER NOT NULL, updated_ms INTEGER NOT NULL, raw TEXT NOT NULL);
        CREATE INDEX IF NOT EXISTS inbound_events_stage ON inbound_events(stage, seq);
        CREATE TABLE IF NOT EXISTS inbound_gaps (id INTEGER PRIMARY KEY AUTOINCREMENT, conversation TEXT NOT NULL, from_ms INTEGER NOT NULL, to_ms INTEGER NOT NULL, status TEXT NOT NULL, reason TEXT NOT NULL, detail TEXT NOT NULL, recovered INTEGER NOT NULL DEFAULT 0, opened_ms INTEGER NOT NULL, updated_ms INTEGER NOT NULL, attempts INTEGER NOT NULL DEFAULT 0, next_retry_ms INTEGER NOT NULL DEFAULT 0, notified_ms INTEGER NOT NULL DEFAULT 0, notice_state TEXT NOT NULL DEFAULT 'pending');
        CREATE TABLE IF NOT EXISTS inbound_meta (key TEXT PRIMARY KEY, value INTEGER NOT NULL);
      `);
      inboundDb.prepare(
        'INSERT INTO inbound_gaps (conversation, from_ms, to_ms, status, reason, detail, opened_ms, updated_ms) VALUES (?, ?, ?, ?, ?, ?, ?, ?)',
      ).run(GROUP_KEY, 1, 2, 'open', 'disconnect', 'Fixture gap', 2, 2);
    } finally {
      inboundDb.close();
    }
    const convDb = new DatabaseSync(path.join(root, 'data/conversations.db'));
    try {
      convDb.exec(`
        PRAGMA journal_mode = WAL;
        PRAGMA synchronous = FULL;
        PRAGMA foreign_keys = ON;
        CREATE TABLE IF NOT EXISTS sessions (id TEXT PRIMARY KEY, conversation TEXT NOT NULL, generation TEXT NOT NULL, UNIQUE(conversation,generation));
        CREATE TABLE IF NOT EXISTS turns (id TEXT PRIMARY KEY, session_id TEXT NOT NULL REFERENCES sessions(id), conversation TEXT NOT NULL, profile TEXT NOT NULL, state TEXT NOT NULL, begun_ms INTEGER NOT NULL, ended_ms INTEGER, result TEXT NOT NULL DEFAULT '');
        CREATE UNIQUE INDEX IF NOT EXISTS one_active_turn ON turns(conversation) WHERE state='running';
        CREATE TABLE IF NOT EXISTS model_attempts (id TEXT PRIMARY KEY, turn_id TEXT NOT NULL REFERENCES turns(id), model TEXT NOT NULL, endpoint TEXT NOT NULL, state TEXT NOT NULL, begun_ms INTEGER NOT NULL, ended_ms INTEGER, response TEXT);
        CREATE TABLE IF NOT EXISTS events (seq INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT NOT NULL REFERENCES sessions(id), turn_id TEXT NOT NULL REFERENCES turns(id), attempt_id TEXT REFERENCES model_attempts(id), kind TEXT NOT NULL, payload TEXT NOT NULL, created_ms INTEGER NOT NULL);
        CREATE INDEX IF NOT EXISTS session_events ON events(session_id,seq);
        CREATE TABLE IF NOT EXISTS tool_runs (id TEXT PRIMARY KEY, turn_id TEXT NOT NULL REFERENCES turns(id), attempt_id TEXT NOT NULL REFERENCES model_attempts(id), call_id TEXT NOT NULL, name TEXT NOT NULL, arguments TEXT NOT NULL, state TEXT NOT NULL, begun_ms INTEGER NOT NULL, ended_ms INTEGER, result TEXT, UNIQUE(attempt_id,call_id));
        CREATE TABLE IF NOT EXISTS turn_ledger_turns (
          id TEXT PRIMARY KEY, begun_order INTEGER NOT NULL, key TEXT NOT NULL, backend TEXT NOT NULL,
          reserved2 INTEGER NOT NULL DEFAULT 0, reason TEXT NOT NULL DEFAULT '', wake_claim TEXT, budget TEXT,
          epoch TEXT NOT NULL DEFAULT '', epochs TEXT NOT NULL DEFAULT '[]', session_id TEXT NOT NULL DEFAULT '',
          inbound TEXT NOT NULL DEFAULT '[]', begun_at INTEGER NOT NULL, started_at INTEGER, resumed_from TEXT,
          tools TEXT NOT NULL DEFAULT '[]', state TEXT NOT NULL, outcome_reason TEXT NOT NULL DEFAULT '',
          pause_reason TEXT NOT NULL DEFAULT '', pause_detail TEXT NOT NULL DEFAULT '', paused_at INTEGER,
          last_pause_reason TEXT NOT NULL DEFAULT '', pause_notified INTEGER NOT NULL DEFAULT 0,
          resolution_notified INTEGER NOT NULL DEFAULT 0, notification_intent INTEGER NOT NULL DEFAULT 0,
          resolution TEXT, resolution_by TEXT NOT NULL DEFAULT '', resolution_applied INTEGER NOT NULL DEFAULT 0,
          ended_at INTEGER, reattaching INTEGER NOT NULL DEFAULT 0
        );
        CREATE INDEX IF NOT EXISTS turn_ledger_turns_order ON turn_ledger_turns(begun_order);
        CREATE INDEX IF NOT EXISTS turn_ledger_turns_key_order ON turn_ledger_turns(key, begun_order);
        CREATE INDEX IF NOT EXISTS turn_ledger_turns_state ON turn_ledger_turns(state);
        CREATE TABLE IF NOT EXISTS turn_ledger_attempts (id INTEGER PRIMARY KEY AUTOINCREMENT, turn_id TEXT NOT NULL REFERENCES turn_ledger_turns(id) ON DELETE CASCADE, rpc_id TEXT NOT NULL, session_id TEXT NOT NULL DEFAULT '', at INTEGER NOT NULL, accepted INTEGER NOT NULL DEFAULT 0, dsh_turn INTEGER, layers TEXT);
        CREATE TABLE IF NOT EXISTS turn_ledger_notes (id INTEGER PRIMARY KEY AUTOINCREMENT, turn_id TEXT NOT NULL REFERENCES turn_ledger_turns(id) ON DELETE CASCADE, at INTEGER NOT NULL, verdict TEXT NOT NULL, detail TEXT NOT NULL DEFAULT '', rpc_id TEXT, outcome TEXT);
        CREATE TABLE IF NOT EXISTS turn_ledger_replacements (id INTEGER PRIMARY KEY AUTOINCREMENT, key TEXT NOT NULL, old_session TEXT NOT NULL, new_session TEXT NOT NULL, reason TEXT NOT NULL DEFAULT '', at INTEGER NOT NULL);
        CREATE TABLE IF NOT EXISTS turn_ledger_resets (id INTEGER PRIMARY KEY AUTOINCREMENT, seq INTEGER NOT NULL, at INTEGER NOT NULL, key TEXT NOT NULL, why TEXT, policy TEXT, mode TEXT);
        CREATE TABLE IF NOT EXISTS turn_ledger_held (id INTEGER PRIMARY KEY AUTOINCREMENT, conversation TEXT NOT NULL, event_key TEXT NOT NULL, at INTEGER NOT NULL);
        CREATE TABLE IF NOT EXISTS turn_ledger_ended_holds (conversation TEXT NOT NULL, event_key TEXT NOT NULL, at INTEGER NOT NULL, PRIMARY KEY (conversation, event_key));
        CREATE TABLE IF NOT EXISTS recovery_reported (event_key TEXT PRIMARY KEY, reported_ms INTEGER NOT NULL);
        CREATE TABLE IF NOT EXISTS turn_ledger_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
        PRAGMA user_version = 3;
      `);
      const seedSession = convDb.prepare('INSERT INTO sessions(id, conversation, generation) VALUES(?, ?, ?)');
      for (const [id, key] of [['fixture-session', GROUP_KEY], ['fixture-session-2', GROUP2_KEY]]) {
        const generation = createHash('sha256').update(TOKENS[key]).digest('hex').slice(0, 16);
        seedSession.run(id, key, generation);
      }
      convDb.prepare("INSERT OR REPLACE INTO turn_ledger_meta(key, value) VALUES('legacy_migrated', '1')").run();
      convDb.prepare("INSERT OR REPLACE INTO turn_ledger_meta(key, value) VALUES('next_seq', '1')").run();
      convDb.prepare("INSERT OR REPLACE INTO turn_ledger_meta(key, value) VALUES('min_record_at', '1')").run();
      convDb.prepare(
        `INSERT INTO turn_ledger_turns(
          id, begun_order, key, backend, reserved2, reason, begun_at, state,
          pause_reason, last_pause_reason, pause_detail, paused_at, notification_intent
        ) VALUES(?, 1, ?, 'harness', 1, 'atMention', 1, 'paused', 'fixture-paused', 'fixture-paused', 'Fixture paused turn', 2, 1)`,
      ).run('fixture-paused-turn', GROUP_KEY);
      convDb.exec('PRAGMA wal_checkpoint(TRUNCATE);');
    } finally {
      convDb.close();
    }
    await fs.writeFile(
      path.join(root, 'data/run-record.jsonl'),
      `${JSON.stringify({
        v: 1, seq: 1, ts: 1, runId: 'fixture-rec', trigger: 'recovery',
        component: 'dsh', event: 'fixture-probe', outcome: 'ok', reason: 'Fixture recovery entry',
      })}\n`,
    );
    await write('data/feedback.json', [{
      id: 'fixture-fb-1', key: GROUP_KEY, level: 'info', message: 'Fixture feedback item', time: 1,
    }]);
    await fs.writeFile(
      path.join(root, 'data/tool-calls.jsonl'),
      `${JSON.stringify({ time: 1, key: GROUP_KEY, name: 'fixture_tool', ok: true, durationMs: 5 })}\n`,
    );
    await fs.writeFile(path.join(root, 'resources/audio/fixture.wav'), silentWavBuffer());
    const env = {
      PATH: process.env.PATH, SystemRoot: process.env.SystemRoot, WINDIR: process.env.WINDIR,
      USERNAME: process.env.USERNAME, HOME: home, USERPROFILE: home,
      APPDATA: path.join(home, 'Roaming'), LOCALAPPDATA: path.join(home, 'Local'),
      TEMP: path.join(home, 'tmp'), TMP: path.join(home, 'tmp'), TZ: 'UTC',
      HER_INSTALL_ROOT: path.join(workspace, 'unused-install-root'),
      HER_TASK_SCHEDULER_FILE: path.join(workspace, 'scheduler.xml'),
    };
    console = await startConsole(root, cli, env, consolePort => write('config/config.json', { ...config, consolePort }));
    const api = (route, body) => new Promise((resolve, reject) => {
      const target = new URL(route, console.origin);
      const payload = body === undefined ? null : JSON.stringify(body);
      const headers = { 'x-console-token': CONSOLE_TOKEN };
      if (payload !== null) {
        headers['content-type'] = 'application/json';
        headers['content-length'] = Buffer.byteLength(payload);
      }
      const req = httpRequest({
        host: '127.0.0.1',
        port: Number(target.port),
        path: target.pathname + target.search,
        method: body === undefined ? 'GET' : 'POST',
        headers,
      }, res => {
        const chunks = [];
        res.on('data', chunk => chunks.push(chunk));
        res.on('end', () => {
          try {
            const raw = Buffer.concat(chunks).toString('utf8');
            const data = raw ? JSON.parse(raw) : {};
            assert.equal(res.statusCode, 200, `${route}: ${raw}`);
            assert.equal(data.ok, true, route);
            resolve(data);
          } catch (err) {
            reject(err);
          }
        });
      });
      req.setTimeout(5000, () => req.destroy(new Error(`API request timeout: ${route}`)));
      req.on('error', reject);
      if (payload !== null) req.write(payload);
      req.end();
    });
    const restart = async () => {
      await console.stop();
      console = undefined;
      // Keep the actual persisted policy, including edits made since first launch.
      const saved = JSON.parse(await fs.readFile(path.join(root, 'config/config.json'), 'utf8'));
      console = await startConsole(root, cli, env, consolePort => write('config/config.json', { ...saved, consolePort }));
    };
    await action({ get origin() { return console.origin; }, api, restart, backupDir: path.join(workspace, 'backups'), root, env });
  } finally {
    try {
      await Promise.allSettled([console?.stop(), world?.close(), feed?.listening ? close(feed) : undefined])
        .then(results => {
          const failures = results.filter(result => result.status === 'rejected');
          if (failures.length) throw new AggregateError(failures.map(result => result.reason), 'Fixture cleanup failed');
        });
    } finally {
      await fs.rm(workspace, { recursive: true, force: true, maxRetries: 10 });
    }
  }
}
