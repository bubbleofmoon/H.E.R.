// Offline checks for the fault-injection controls of the fake world.
// Run: node --test her/tests/fixtures/fake-world-faults-selfcheck.mjs
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { randomUUID } from 'node:crypto';
import { developmentRoot } from '../../../scripts/fixture-paths.mjs';
import http from 'node:http';
import { test } from 'node:test';
import { startFakeWorld, groupLeaks, secretsInText, redactedLogHasNoSecrets } from './fake-world.mjs';

const baseScenario = (extra = {}) => ({
  selfId: 1, selfNickname: 'bot', inbound: [],
  model: { ...extra.model },
  ...Object.fromEntries(Object.entries(extra).filter(([k]) => k !== 'model')),
});

async function withWorld(extra, fn) {
  const home = developmentRoot(path.join(os.tmpdir(), `fw-selfcheck-${randomUUID()}`));
  fs.mkdirSync(home);
  const world = await startFakeWorld({ scenario: baseScenario(extra) });
  try { await fn(world); } finally { await world.close(); fs.rmSync(home, { recursive: true, force: true }); }
}

async function chat(world, model, text = 'hi', stream = false) {
  const res = await fetch(`${world.model}/v1/chat/completions`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ model, stream, messages: [{ role: 'user', content: text }] }),
    signal: AbortSignal.timeout(400),
  });
  const body = await res.text();
  let json = null;
  try { json = JSON.parse(body); } catch { /* SSE or non-JSON */ }
  return { status: res.status, json, body };
}

test('default model completion responds and records requests', async () => {
  await withWorld({}, async (world) => {
    const r = await chat(world, 'model-a', 'hello', false);
    assert.equal(r.status, 200);
    assert.equal(r.json.choices[0].message.content, 'synthetic reply');
    assert.equal(world.log.filter((e) => e.side === 'model' && e.kind === 'request').length, 1);
  });
});

test('model fault matches model and honours times and after', async () => {
  await withWorld({
    model: {
      faults: [
        { model: 'bad', after: 1, times: 2, respond: { status: 500, body: '{"error":"boom"}' } },
      ],
    },
  }, async (world) => {
    assert.equal((await chat(world, 'bad')).status, 200);
    assert.equal((await chat(world, 'bad')).status, 500);
    assert.equal((await chat(world, 'good')).status, 200);
    assert.equal((await chat(world, 'bad')).status, 500);
    assert.equal((await chat(world, 'bad')).status, 200);
    assert.equal(world.modelFaultsApplied(), 2);
  });
});

test('model fault closeSocket resets connection and delayMs delays answer', async () => {
  await withWorld({
    model: {
      faults: [
        { model: 'm-drop', times: 1, respond: { closeSocket: true } },
        { model: 'm-slow', times: 1, respond: { delayMs: 150 } },
      ],
    },
  }, async (world) => {
    await assert.rejects(chat(world, 'm-drop'));
    assert.equal((await chat(world, 'm-drop')).status, 200);
    const t0 = Date.now();
    assert.equal((await chat(world, 'm-slow')).status, 200);
    assert.ok(Date.now() - t0 >= 140);
  });
});

test('model faults can be added and cleared at runtime', async () => {
  await withWorld({}, async (world) => {
    world.addModelFault({ model: '*', respond: { status: 503 } });
    assert.equal((await chat(world, 'm1')).status, 503);
    world.clearModelFaults();
    assert.equal((await chat(world, 'm1')).status, 200);
  });
});

test('OneBot http fault: retcode, status and hang; per action, times limited', async () => {
  await withWorld({ onebotFaults: [{ action: 'send_private_msg', times: 1, respond: { retcode: 1200, status: 'failed', wording: 'nope' } }, { action: 'get_status', respond: { data: { online: false, good: false } } }, { action: 'send_group_msg', times: 1, respond: { httpStatus: 502 } }, { action: 'get_msg', times: 1, respond: { hang: true } }] }, async (world) => {
    const post = async (action, body) => (await fetch(`${world.onebot}/${action}`, { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify(body), signal: AbortSignal.timeout(400) }));
    const a = await (await post('send_private_msg', { user_id: 1, message: 'x' })).json();
    assert.equal(a.retcode, 1200);
    const b = await (await post('send_private_msg', { user_id: 1, message: 'x' })).json();
    assert.equal(b.retcode, 0, 'second call is no longer faulted');
    assert.deepEqual((await (await post('get_status', {})).json()).data, { online: false, good: false });
    assert.equal((await post('send_group_msg', { group_id: 2, message: 'x' })).status, 502);
    await assert.rejects(post('get_msg', { message_id: 1 }));
    assert.equal(world.log.filter((e) => e.side === 'onebot' && e.kind === 'action' && e.action === 'send_private_msg').length, 2, 'faulted calls are still recorded');
  });
});

test('OneBot websocket upgrade fault answers 401 N times; closeOnebotSockets drops connected clients', async () => {
  await withWorld({}, async (world) => {
    world.setOnebotUpgradeFault({ status: 401, times: 1 });
    const upgrade = () => new Promise((resolve) => {
      const port = new URL(world.onebot).port;
      const req = http.request({ host: '127.0.0.1', port, headers: { Connection: 'Upgrade', Upgrade: 'websocket', 'Sec-WebSocket-Key': 'dGhlIHNhbXBsZSBub25jZQ==', 'Sec-WebSocket-Version': '13' } });
      req.on('response', (res) => { resolve({ status: res.statusCode, socket: null }); res.resume(); });
      req.on('upgrade', (res, socket) => resolve({ status: res.statusCode, socket }));
      req.on('error', () => resolve({ status: 0 }));
      req.end();
    });
    assert.equal((await upgrade()).status, 401);
    const ok = await upgrade();
    assert.equal(ok.status, 101);
    let closed = false;
    ok.socket.on('close', () => { closed = true; });
    assert.equal(world.closeOnebotSockets({ code: 1006 }), 1);
    await new Promise((r) => setTimeout(r, 100));
    assert.ok(closed);
    assert.deepEqual(world.log.filter((e) => e.kind === 'onebot-upgrade-refused').map((e) => e.status), [401]);
  });
});

test('group leak scan flags internal error, restart and model text sent to a group but not owner private alerts', () => {
  const log = [
    { side: 'onebot', kind: 'action', action: 'send_group_msg', params: { group_id: 1, message: '正常回复' } },
    { side: 'onebot', kind: 'action', action: 'send_group_msg', params: { group_id: 1, message: '⚠️ agent 处理出错（group:1）：boom' } },
    { side: 'onebot', kind: 'action', action: 'send_group_msg', params: { group_id: 1, message: [{ type: 'text', data: { text: '模型调用失败 deepseek-official/deepseek-flash' } }] } },
    { side: 'onebot', kind: 'action', action: 'send_private_msg', params: { user_id: 8808, message: '⚠️ agent 处理出错（group:1）：boom' } },
    { side: 'onebot', kind: 'action', action: 'send_group_msg', params: { group_id: 1, message: 'bridge restarted' } },
  ];
  const leaks = groupLeaks(log);
  assert.deepEqual(leaks.map((l) => l.params.group_id), [1, 1, 1]);
  assert.equal(groupLeaks(log, { extra: [/正常/] }).length, 4);
  assert.deepEqual(groupLeaks([log[0], log[3]]), []);
});

test('secret scan finds fixture tokens, cookie values and paths in text; clean text passes', () => {
  const dirty = 'token=parity-onebot-token cookie dsh-auth-abc=v1.x.y /root/secret/file C:\\qqbot\\config.json';
  const found = secretsInText(dirty, { extra: ['hello'] });
  assert.ok(found.includes('parity-onebot-token') && found.some((f) => f.startsWith('dsh-auth-')) && found.some((f) => f.includes('/root/')) && found.some((f) => /qqbot/i.test(f)));
  assert.deepEqual(secretsInText('component=onebot event=down outcome=failed reason=connection refused'), []);
  const dir = developmentRoot(path.join(os.tmpdir(), `fw-scan-${randomUUID()}`));
  fs.mkdirSync(dir);
  fs.writeFileSync(path.join(dir, 'a.jsonl'), '{"reason":"ok"}\n');
  fs.writeFileSync(path.join(dir, 'b.log'), 'leaked parity-agent-token');
  const res = redactedLogHasNoSecrets([path.join(dir, 'a.jsonl'), path.join(dir, 'b.log')]);
  assert.equal(res.clean, false);
  assert.deepEqual(res.hits.map((h) => path.basename(h.file)), ['b.log']);
  fs.rmSync(dir, { recursive: true, force: true });
});

test('OneBot bearer tokens are enforced only when configured: HTTP action and WebSocket upgrade', async () => {
  await withWorld({ onebotTokens: { http: 'http-ok', ws: 'ws-ok' } }, async (world) => {
    const call = (token) => fetch(`${world.onebot}/get_status`, { method: 'POST', headers: { 'content-type': 'application/json', ...(token ? { authorization: `Bearer ${token}` } : {}) }, body: '{}' });
    assert.equal((await call('stale')).status, 401);
    assert.equal((await call('http-ok')).status, 200);
    const upgrade = (token) => new Promise((resolve) => {
      const req = http.request(`${world.onebot}/`, { headers: { connection: 'Upgrade', upgrade: 'websocket', 'sec-websocket-key': 'dGhlIHNhbXBsZSBub25jZQ==', 'sec-websocket-version': '13', ...(token ? { authorization: `Bearer ${token}` } : {}) } });
      req.on('response', (res) => { resolve({ status: res.statusCode }); res.resume(); });
      req.on('upgrade', (res, socket) => { resolve({ status: res.statusCode, socket }); });
      req.on('error', () => resolve({ status: 0 }));
      req.end();
    });
    assert.equal((await upgrade('http-ok')).status, 401, 'the HTTP token is not the WebSocket token');
    const ok = await upgrade('ws-ok');
    assert.equal(ok.status, 101);
    ok.socket.destroy();
    world.setOnebotTokens(null);
    assert.equal((await call('anything')).status, 200, 'enforcement stops when cleared');
  });
});
