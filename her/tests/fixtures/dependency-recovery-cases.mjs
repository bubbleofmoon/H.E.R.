#!/usr/bin/env node
// Ticket 25 phase B: Rust-only behaviour of the dependency-recovery work, through the fault-injecting fake world
// (fake-world.mjs) and the real candidate processes (live bridge + console). Run by
// `her/tests/dependency_recovery_e2e.rs`, one case per Rust test, or by hand:
//
//   node her/tests/fixtures/dependency-recovery-cases.mjs --candidate <her> [--case <name>] [--out <dir>]
//
// A case passes when every assertion holds; the exit code is 0 only then. Cases poll the fake world's log, the run
// record and the ledger; there are no fixed sleeps except where a bounded absence ("nothing else arrives") is the claim.
import fs from 'node:fs';
import http from 'node:http';
import path from 'node:path';
import assert from 'node:assert/strict';
import { developmentRoot } from '../../../scripts/fixture-paths.mjs';
import { pathToFileURL } from 'node:url';
import {
  startRustSide, httpCall, waitHttp, waitPromptIdentity, sleep, waitFor, modelCalls, privateTextsTo, groupLeaksOf, scanSideForSecrets, readState,
  CONSOLE_TOKEN, GROUP, GROUP_KEY, GROUP2_KEY, OWNER_KEY, TOKENS, convRecord, defaultWake, onebotResponder,
} from './rust-world.mjs';

let nextId = 25000;
const groupMessage = (text, user = 10001) => ({
  post_type: 'message', message_type: 'group', sub_type: 'normal', message_id: ++nextId, group_id: GROUP, user_id: user, self_id: 401,
  time: Math.floor(Date.now() / 1000), sender: { user_id: user, nickname: 'tester', card: '' }, message: [{ type: 'text', data: { text } }], raw_message: text,
});
const wakeState = () => ({
  paused: false,
  conversations: {
    [GROUP_KEY]: convRecord(GROUP_KEY, { wakeConfig: defaultWake({ mode: 'active', batchWindowMs: 300, triggers: { ...defaultWake().triggers, anyMessage: true } }) }),
    [GROUP2_KEY]: convRecord(GROUP2_KEY),
    [OWNER_KEY]: convRecord(OWNER_KEY),
  },
});
const prompts = (side) => modelCalls(side);
const promptsWith = (side, marker) => prompts(side).filter((e) => String(e.text).includes(marker));
const api = (side, p, extra = {}) => httpCall(side, { path: p, headers: { 'x-console-token': CONSOLE_TOKEN }, ...extra });
const records = async (side, query = '') => (await api(side, `/api/recovery-record${query}`)).json?.records ?? [];
const recordFile = (side) => path.join(side.dataDir, 'run-record.jsonl');
const turns = async (side) => (await api(side, '/api/turns')).json?.turns ?? [];
const push = (side, event) => assert.equal(side.world.pushInbound(event), 1, 'one connected bridge required');
const until = async (what, predicate, timeoutMs = 40_000) => assert.ok(await waitFor(predicate, { timeoutMs }), `timeout waiting for: ${what}`);
const base = (over = {}) => ({
  mode: 'reserved2', state: wakeState(), responder: onebotResponder, config: { ackMessage: '' },
  ...over,
});

const modelAlert = (model = 'ma', cls = 'backend', code = 'upstream') => `[group:420042] 模型/后端回合失败：backend=harness provider=openai model=${model} class=${cls} code=${code}`;

const CASES = {
  async 'rust-world-native-console-transport'(ctx) {
    const observed = [];
    const expected = { nickname: 'fixture bot', userId: '401' };
    const server = http.createServer(async (req, res) => {
      const chunks = [];
      for await (const chunk of req) chunks.push(chunk);
      observed.push({ path: req.url, method: req.method, headers: req.headers, body: Buffer.concat(chunks).toString('utf8') });
      res.writeHead(req.url === '/api/health' ? 404 : 200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ self: expected }));
    });
    await new Promise((resolve, reject) => {
      server.once('error', reject);
      server.listen(0, '127.0.0.1', resolve);
    });
    try {
      const { port } = server.address();
      assert.equal(await waitHttp(port, 5000), true);
      assert.deepEqual((await waitPromptIdentity(port, { exitCode: null }, expected, 5000)).self, expected);
      const rawBody = '{"fixture":"测试"}';
      assert.equal((await httpCall({ port }, { path: '/fixture', method: 'POST', rawBody, contentType: 'application/json; charset=utf-8' })).status, 200);
      assert.deepEqual(observed.map(entry => entry.path), ['/api/health', '/api/status', `/api/socialV2/prompt?key=${GROUP_KEY}`, '/fixture']);
      for (const entry of observed) {
        assert.ok(!Object.keys(entry.headers).some(name => name.startsWith('sec-fetch-')), `${entry.path} must send no Fetch Metadata`);
        assert.equal(entry.headers['x-console-token'], CONSOLE_TOKEN);
      }
      assert.equal(observed[3].method, 'POST');
      assert.equal(observed[3].body, rawBody);
      assert.equal(observed[3].headers['content-type'], 'application/json; charset=utf-8');
      assert.equal(Number(observed[3].headers['content-length']), Buffer.byteLength(rawBody));
    } finally {
      server.closeAllConnections();
      await new Promise(resolve => server.close(resolve));
    }
    const side = await ctx.start(base());
    assert.equal((await api(side, '/api/status')).status, 200);
  },

  // A reply timeout never re-delivers the whole prompt to the next candidate; the turn settles and revokes the old epoch.
  async 'turn-timeout-never-redelivers-the-prompt'(ctx) {
    const side = await ctx.start(base({
      mode: 'chat',
      harness: { routes: [{ id: 'pa', model: 'ma' }, { id: 'pb', model: 'mb' }] },
      configure: (config) => { config.socialV2.turnTimeoutSecs = 3; },
      replyForPrompt: () => ({ hang: true }),
    }));
    push(side, groupMessage('timeout-once'));
    await until('the prompt reached primary route', () => promptsWith(side, 'timeout-once').length >= 1);
    await until('the turn settled', async () => (await turns(side)).some((t) => ['failed', 'abandoned', 'paused', 'cancelled'].includes(t.state)), 40_000);
    const rotatedToken = readState(side)?.conversations?.[GROUP_KEY]?.agentToken;
    assert.ok(typeof rotatedToken === 'string' && rotatedToken.length > 0, 'the selected conversation must retain its new epoch');
    assert.notEqual(rotatedToken, TOKENS[GROUP_KEY], 'the abandoned collector epoch must be revoked');
    assert.equal(promptsWith(side, 'timeout-once').length, 1, 'the prompt was delivered to a second candidate after a timeout');
    assert.equal(modelCalls(side, 'mb').length, 0, 'the fallback candidate was called after a timeout');
    assert.deepEqual(groupLeaksOf(side), [], 'no internal text in the group');
    // The abandoned attempt's token is dead: a late send with it is refused and reaches no group.
    const late = await httpCall(side, { method: 'POST', path: '/api/socialV2/send-message', consoleAuth: false, headers: { 'x-agent-token': TOKENS[GROUP_KEY] }, body: { key: GROUP_KEY, text: 'late message from the abandoned attempt' } });
    assert.ok([401, 403].includes(late.status), `a late send with the abandoned attempt's token answered ${late.status} ${JSON.stringify(late.json)}`);
    assert.ok(!side.world.log.some((e) => e.side === 'onebot' && e.action === 'send_group_msg' && JSON.stringify(e.params).includes('late message')), 'the late send reached the group');
  },

  // A model error fails over and sends one content-free administrator alert; the group sees nothing,
  // and no secret reaches the run record, the activity log or the process output.
  async 'model-error-fails-over-with-alerts-and-no-leaks'(ctx) {
    const side = await ctx.start(base({
      harness: { routes: [{ id: 'pa', model: 'ma' }, { id: 'pb', model: 'mb' }] },
      replyForPrompt: (_text, { model }) => (
        model === 'ma'
          ? { status: 500, body: JSON.stringify({ error: { message: 'provider exploded Bearer abcdefabcdefghijabcdefabcdefghij at /root/secret/place' } }) }
          : { text: 'synthetic reply' }
      ),
    }));
    push(side, groupMessage('please fail once'));
    await until('the fallback delivered the prompt', () => promptsWith(side, 'please fail once').some((e) => e.model === 'mb'));
    await until('one metadata-only owner alert', () => privateTextsTo(side).includes(modelAlert('ma', 'backend', 'BACKEND_ERROR')));
    const texts = privateTextsTo(side);
    assert.deepEqual(texts, [modelAlert('ma', 'backend', 'BACKEND_ERROR')], 'one alert with metadata, no provider error text');
    assert.ok(!texts.some((t) => t.includes('abcdefabcdefghijabcdef') || t.includes('/root/secret')), 'a credential or path reached the administrator');
    assert.deepEqual(groupLeaksOf(side), [], 'the group saw internal text');
    const scan = scanSideForSecrets(side, { files: [recordFile(side), path.join(side.dataDir, 'qq-activity.log')], extra: ['abcdefabcdefghijabcdefabcdefghij'] });
    assert.ok(scan.clean, `secrets in logs/records: ${JSON.stringify(scan)}`);
  },

  // Every candidate fails: report one conversation/class alert and retain the full local chain evidence.
  async 'all-candidates-fail-exhausted-alert-and-texts'(ctx) {
    const side = await ctx.start(base({
      harness: { routes: [{ id: 'pa', model: 'ma' }, { id: 'pb', model: 'mb' }] },
      replyForPrompt: (text) => (
        text.includes('【提醒】')
          ? { text: 'synthetic reply' }
          : { status: 500, body: JSON.stringify({ error: { message: 'everything exploded' } }) }
      ),
    }));
    push(side, groupMessage('fail all'));
    await until('the chain ended failed', async () => (await turns(side)).some(t => t.state === 'failed'));
    await until('one private alert', () => privateTextsTo(side).length >= 1);
    await sleep(2500);
    const texts = privateTextsTo(side);
    assert.ok(texts.includes(modelAlert('ma', 'backend', 'BACKEND_ERROR')), `expected primary model alert in ${JSON.stringify(texts)}`);
    assert.ok(modelCalls(side, 'ma').length >= 1 && modelCalls(side, 'mb').length >= 1, 'both routes were attempted');
    const recs = await records(side, '?limit=200');
    assert.ok(recs.some((r) => r.component === 'model-chain' && r.event === 'failover-step'), 'the step is on the record');
    assert.ok(recs.some((r) => r.component === 'model-chain' && r.event === 'routes-all-failed'), 'the exhaustion is on the record');
    assert.ok(recs.some((r) => r.component === 'alert' && r.event === 'owner-alert-model-failure-group-420042-backend' && r.outcome === 'skipped'), 'the deduplicated message is on the record');
    assert.deepEqual(groupLeaksOf(side), [], 'no internal text in the group');
  },

  // Two failures of one class inside a minute share one private metadata alert.
  async 'second-failover-step-alert-is-deduplicated-inside-a-minute'(ctx) {
    const side = await ctx.start(base({
      harness: { routes: [{ id: 'pa', model: 'ma' }, { id: 'pb', model: 'mb' }, { id: 'pc', model: 'mc' }] },
      replyForPrompt: (text, { model }) => (
        text.includes('【提醒】')
          ? { text: 'synthetic reply' }
          : ['ma', 'mb'].includes(model)
            ? { status: 500, body: JSON.stringify({ error: { message: 'twice exploded' } }) }
            : { text: 'synthetic reply' }
      ),
    }));
    push(side, groupMessage('fail twice'));
    await until('third route succeeded', () => modelCalls(side, 'mc').length >= 1);
    await until('one administrator message', () => privateTextsTo(side).length >= 1);
    await sleep(2500);
    assert.deepEqual(privateTextsTo(side), [modelAlert('ma', 'backend', 'BACKEND_ERROR')], 'same class within the window is deduplicated');
    assert.ok((await records(side, '?limit=200')).filter((r) => r.component === 'model-chain' && r.event === 'failover-step').length >= 2);
  },

  // A model error noted by an earlier attempt must not hide a different failure of the last attempt: the second candidate
  // hangs until turn timeout, and the chat worker still tells the administrator.
  async 'a-stale-model-error-note-does-not-hide-a-later-different-failure'(ctx) {
    const side = await ctx.start(base({
      mode: 'chat', state: { conversations: {} },
      harness: { routes: [{ id: 'pa', model: 'ma' }, { id: 'pb', model: 'mb' }] },
      configure: (config) => { config.socialV2.turnTimeoutSecs = 3; },
      replyForPrompt: (_text, { model }) => (
        model === 'ma'
          ? { status: 500, body: JSON.stringify({ error: { message: 'primary exploded' } }) }
          : { hang: true }
      ),
    }));
    push(side, groupMessage('stale note one'));
    await until('both candidates were tried', () => promptsWith(side, 'stale note one').some((e) => e.model === 'mb'));
    await until('the timeout of the last candidate was reported independently', () => privateTextsTo(side).includes(modelAlert('mb', 'timeout', 'TIMEOUT')), 40_000);
    assert.deepEqual(privateTextsTo(side), [modelAlert('ma', 'backend', 'BACKEND_ERROR'), modelAlert('mb', 'timeout', 'TIMEOUT')]);
  },

  // The failover retry cap of two holds per turn across routes, and the degraded route is sticky for the next turn.
  async 'retry-cap-holds-across-messages-and-the-degraded-candidate-is-sticky'(ctx) {
    let succeedMc = false;
    const side = await ctx.start(base({
      harness: { routes: [{ id: 'pa', model: 'ma' }, { id: 'pb', model: 'mb' }, { id: 'pc', model: 'mc' }, { id: 'pd', model: 'md' }] },
      configure: (config) => { config.socialV2.wake.maxWakeConfigReminders = 1; },
      replyForPrompt: (text, { model }) => {
        if (text.includes('【提醒】')) return { text: 'synthetic reply' };
        if (model === 'mc' && succeedMc) return { text: 'synthetic reply' };
        return ['ma', 'mb', 'mc'].includes(model)
          ? { status: 500, body: JSON.stringify({ error: { message: 'still exploding' } }) }
          : { text: 'synthetic reply' };
      },
    }));
    const chatPromptModels = () => prompts(side).filter((p) => !String(p.text).includes('【提醒】')).map((p) => p.model);
    push(side, groupMessage('cap one'));
    await until('message one walked two failovers and gave up', () => promptsWith(side, 'cap one').length >= 3);
    await until('message one ended', async () => (await turns(side)).some((t) => t.state === 'failed'));
    await until('the failed turn finished its wake closure', () => side.stdout().includes(`[reserved2] ${GROUP_KEY} turn ended:`)
      && readState(side)?.conversations?.[GROUP_KEY]?.wakeConfig?.mode === 'diving'
      && readState(side)?.conversations?.[GROUP_KEY]?.wakeConfig?.triggers?.anyMessage === false);
    assert.deepEqual(chatPromptModels(), ['ma', 'mb', 'mc'], 'two failovers spent, the third candidate is where it stopped (md never tried)');
    succeedMc = true;
    const wakeAgain = await httpCall(side, { method: 'POST', path: '/api/socialV2/wake-config', body: { key: GROUP_KEY, config: { mode: 'active', infinite: true, triggers: { anyMessage: true }, batchWindowMs: 300 } }, headers: { 'x-agent-token': TOKENS[GROUP_KEY] } });
    assert.equal(wakeAgain.status, 200, 'the conversation is armed for a second message');
    push(side, groupMessage('cap two'));
    await until('message two reached the sticky degraded route', () => promptsWith(side, 'cap two').length >= 1);
    await until('message two ended', async () => (await turns(side)).some((t) => t.state === 'completed'));
    await sleep(1500);
    assert.deepEqual(chatPromptModels(), ['ma', 'mb', 'mc', 'mc'], 'the sticky degraded route mc starts the next turn');
    assert.equal(promptsWith(side, 'cap two').length, 1, 'message two was delivered once');
  },

  // The bridge writes the startup and connection failure to the run record and serves it behind the token, paginated.
  async 'startup-failure-is-on-the-run-record-and-served-behind-the-token'(ctx) {
    const side = await ctx.start(base({ reconnect: true, onebotUpgradeFault: { status: 401, times: 1 } }));
    assert.ok(fs.existsSync(recordFile(side)), 'the run record exists');
    const unauth = await httpCall(side, { path: '/api/recovery-record', consoleAuth: false });
    assert.ok([401, 403].includes(unauth.status), `the route answered ${unauth.status} without the console token`);
    const page = await api(side, '/api/recovery-record?limit=1');
    assert.equal(page.status, 200);
    assert.equal(page.json.records.length, 1);
    const all = await records(side, '?limit=200');
    const start = all.find((r) => r.component === 'process' && r.event === 'start');
    const connectFailed = all.find((r) => r.component === 'onebot' && r.event === 'connect-failed');
    assert.ok(start && connectFailed, `startup records missing: ${JSON.stringify(all.map((r) => `${r.component}/${r.event}`))}`);
    assert.equal(connectFailed.outcome, 'failed');
    assert.ok(start.seq < connectFailed.seq, `the start record (seq ${start.seq}) must precede the gateway failure (seq ${connectFailed.seq})`);
    const next = page.json.nextBefore;
    if (all.length > 1) assert.ok(next, 'a further page exists');
    const stat = fs.statSync(recordFile(side));
    assert.ok(stat.size < 600 * 1024, 'the record is bounded');
    assert.ok(scanSideForSecrets(side, { files: [recordFile(side)] }).files.clean, 'no secret or path in the record');
  },

  // A long gateway outage is paced by the backoff: no storm, one streak warning, and recovery resets the pace.
  async 'gateway-reconnects-back_off-instead-of-storming'(ctx) {
    const side = await ctx.start(base({ reconnect: true }));
    const attempts = () => side.world.log.filter((e) => e.side === 'onebot' && e.kind === 'onebot-upgrade-refused').length;
    side.world.setOnebotUpgradeFault({ status: 401 });
    side.world.closeOnebotSockets({ code: 1006 });
    const t0 = Date.now();
    await sleep(45_000);
    const n = attempts();
    assert.ok(n >= 3, `the bridge stopped trying: ${n}`);
    assert.ok(n <= 8, `a reconnect storm: ${n} refused upgrades in ${(Date.now() - t0) / 1000}s (the old flat 5 s loop would make ~9)`);
    const rec = await records(side, '?limit=200');
    assert.ok(rec.some((r) => r.component === 'onebot' && r.event === 'connect-streak'), 'the streak warning is on the record');
    assert.equal(rec.filter((r) => r.component === 'onebot' && r.event === 'connect-streak' && !r.repeat).length, 1, 'one warning per outage');
    side.world.setOnebotUpgradeFault(null);
    await until('the bridge reconnected', () => rec.length >= 0 && side.world.log.filter((e) => e.side === 'onebot' && e.kind === 'ws-open').length >= 2, 60_000);
    await until('reconnect is recorded', async () => (await records(side, '?limit=200')).some((r) => r.component === 'onebot' && r.event === 'reconnected'), 20_000);
  },

  // SnowLuma self-heal: the token in config.json is stale; the account file has the working ones.
  async 'snowluma-token-self-heal-writes-only-the-selected-config'(ctx) {
    const home = path.join(ctx.dir, 'snowluma-home');
    const side = await ctx.start(base({
      reconnect: true,
      onebotTokens: { http: 'new-http-token-25', ws: 'new-ws-token-25' },
      configure: (config, world) => {
        fs.mkdirSync(path.join(home, 'config'), { recursive: true });
        const port = Number(new URL(world.onebot).port);
        fs.writeFileSync(path.join(home, 'config', 'onebot_401.json'), JSON.stringify({ networks: {
          httpServers: [{ accessToken: 'new-http-token-25', host: '127.0.0.1', port }],
          wsServers: [{ accessToken: 'new-ws-token-25', host: '127.0.0.1', port }],
        } }));
        config.snowluma = { ...config.snowluma, accessToken: 'stale-token-25', homeDir: home };
      },
    }));
    const cfg = JSON.parse(fs.readFileSync(side.configPath, 'utf8'));
    assert.equal(cfg.snowluma.accessToken, 'new-http-token-25', 'the healed HTTP token was written to the selected config');
    assert.equal(cfg.snowluma.wsAccessToken, 'new-ws-token-25', 'the healed WebSocket token was written to the selected config');
    assert.ok(side.world.log.some((e) => e.side === 'onebot' && e.kind === 'ws-open' && e.auth === 'Bearer new-ws-token-25'), 'the bridge connected with the account\'s WebSocket token');
    assert.ok(!side.stdout().includes('new-http-token-25') && !side.stdout().includes('new-ws-token-25') && !side.stderr().includes('new-ws-token-25'), 'a token reached the process output');
    assert.ok(scanSideForSecrets(side, { files: [recordFile(side)], extra: ['new-http-token-25', 'new-ws-token-25', 'stale-token-25'] }).files.clean, 'a token reached the run record');
    assert.ok((await records(side, '?limit=200')).some((r) => r.component === 'snowluma' && r.event === 'token-heal' && r.outcome === 'ok'));
  },

  async 'snowluma-follow-discovered-endpoint-false-never-writes-the-endpoint'(ctx) {
    const home = path.join(ctx.dir, 'snowluma-home');
    const side = await ctx.start(base({
      reconnect: true,
      onebotTokens: { http: 'new-http-token-25', ws: 'new-ws-token-25' },
      configure: (config, world) => {
        fs.mkdirSync(path.join(home, 'config'), { recursive: true });
        const port = Number(new URL(world.onebot).port);
        // the account file names ANOTHER loopback port: with followDiscoveredEndpoint:false it must be ignored
        fs.writeFileSync(path.join(home, 'config', 'onebot_401.json'), JSON.stringify({ networks: {
          httpServers: [{ accessToken: 'new-http-token-25', host: '127.0.0.1', port }],
          wsServers: [{ accessToken: 'new-ws-token-25', host: '127.0.0.1', port: port + 1 }],
        } }));
        config.snowluma = { ...config.snowluma, accessToken: 'stale-token-25', homeDir: home, followDiscoveredEndpoint: false };
      },
    }));
    const cfg = JSON.parse(fs.readFileSync(side.configPath, 'utf8'));
    assert.equal(cfg.snowluma.accessToken, 'new-http-token-25', 'the token is healed');
    assert.equal(cfg.snowluma.wsAccessToken, 'new-ws-token-25', 'the WebSocket token is healed');
    assert.ok(!('httpUrl' in cfg.snowluma && cfg.snowluma.httpUrl.endsWith(`:${Number(new URL(side.world.onebot).port) + 1}`)), 'the discovered endpoint was not written');
    assert.ok(!JSON.stringify(cfg.snowluma).includes(`${Number(new URL(side.world.onebot).port) + 1}`), 'no discovered port was persisted');
  },

  // Kill between "the turn is proven not executed" and "its events were handed back": nothing reruns on restart,
  // the event stays interrupted for the administrator, and the administrator is told once.
  async 'a-crash-after-a-turn-ended-resumed-is-visible-and-never-reruns-it'(ctx) {
    const side = await ctx.start(base());
    side.world.addModelFault({ model: '*', respond: { hang: true } });
    push(side, groupMessage('crash-window'));
    await until('the turn began and sent its uncompleted request', async () => (await turns(side)).some((t) => ['begun', 'attempted', 'running'].includes(t.state)) && promptsWith(side, 'crash-window').length >= 1, 30_000);
    const preCrashCalls = promptsWith(side, 'crash-window').length;
    await side.killLive();
    side.world.clearModelFaults();
    // restart with the fault seam: recovery proves no tool/send executed, ends it `resumed`, and exits before handing back
    const child = side.spawnLive({ HER_FAULT_EXIT_AFTER_RESUMED: '1' });
    await until('the process exited at the seam', () => side.liveExit() !== null, 30_000);
    assert.equal(side.liveExit(), 86, `the fault seam did not fire (is this a --features parity-clock build?): exit ${side.liveExit()} ${side.stderr().slice(-300)}`);
    void child;
    // normal restart: the event is interrupted, never re-executed, and the administrator is told once
    await side.restart();
    await until('the administrator was told', () => privateTextsTo(side).some((t) => t.includes('交回消息前停止')), 40_000);
    assert.equal(privateTextsTo(side).filter((t) => t.includes('交回消息前停止')).length, 1, 'told once');
    assert.equal(promptsWith(side, 'crash-window').length, preCrashCalls, 'the message was re-executed after its turn was proven not executed and never handed back');
    assert.ok((await records(side, '?limit=200')).some((r) => r.component === 'queue' && r.event === 'resumed-not-handed-back'), 'the record names it');
    const gaps = await api(side, '/api/inbound/gaps');
    assert.ok(JSON.stringify(gaps.json).includes('interrupted'), 'the administrator view shows the interrupted event');
    assert.deepEqual(groupLeaksOf(side), [], 'no internal text in the group');
  },
};

async function main() {
  const arg = (k, def) => (process.argv.includes(k) ? process.argv[process.argv.indexOf(k) + 1] : def);
  const candidate = path.resolve(arg('--candidate', process.env.HER_PARITY_CANDIDATE ?? ''));
  const out = path.resolve(arg('--out', path.join(process.env.TMPDIR ?? '/tmp', `dependency-recovery-${process.pid}`)));
  assert.ok(fs.existsSync(candidate), '--candidate <her> is required');
  developmentRoot(out, candidate);
  fs.mkdirSync(out, { recursive: true });
  const only = arg('--case', '');
  const names = Object.keys(CASES).filter((n) => !only || n === only);
  assert.ok(names.length, `no such case: ${only}`);
  let failedAny = false;
  for (const name of names) {
    const dir = path.join(out, name);
    let side = null;
    const notes = [];
    const ctx = {
      dir,
      note: (n) => notes.push(n),
      start: async (opts) => { side = await startRustSide(dir, candidate, opts); return side; },
    };
    try {
      await CASES[name](ctx);
      console.log(`PASS ${name}${notes.length ? ` ${JSON.stringify(notes)}` : ''}`);
    } catch (error) {
      failedAny = true;
      console.log(`FAIL ${name}\n${error.stack}`);
      if (side) console.log(`--- stderr tail ---\n${side.stderr().slice(-1500)}\n--- stdout tail ---\n${side.stdout().slice(-1500)}`);
    } finally {
      if (side) {
        fs.writeFileSync(path.join(out, `${name}.raw.json`), JSON.stringify({ world: side.world.log, stdout: side.stdout(), stderr: side.stderr() }, null, 2));
        await side.stop();
      }
    }
  }
  process.exitCode = failedAny ? 1 : 0;
}
if (process.argv[1] && import.meta.url === pathToFileURL(path.resolve(process.argv[1])).href) main().catch((e) => { console.error(e); process.exitCode = 1; });
export { CASES };
