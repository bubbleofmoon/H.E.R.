import fs from 'node:fs';
import path from 'node:path';
import { randomBytes, randomInt, randomUUID } from 'node:crypto';
import { check, hash, plain, read, reason } from './safety.mjs';
import { api, cleanup, doctor, evidence, file, launch, load, session, until, world } from './runtime.mjs';
import { mcp } from './mcp.mjs';

const nonce = () => randomBytes(10).toString('hex');
async function verifyMemory(s, key, content, id) {
  const result = await api(s, '/api/memory/search?key=' + encodeURIComponent(key) + '&query=' + content, key);
  check(result.count === 1 && result.memories?.length === 1 &&
    result.memories[0].content === content && result.memories[0].id === id &&
    fs.statSync(plain(file(s, 'data/memory.db'))).size > 0, 'Independent memory readback failed');
  return { id, digest: hash(content), count: result.count };
}
async function remember(call, content) {
  check(!(await call('memory_search', { query: content })).includes(content), 'Fact already present');
  const match = /^已记住（#(\d+)）。$/u.exec(await call('memory_write', { content, kind: 'fact' }));
  check(Number(match?.[1]) > 0, 'Missing new memory ID');
  const found = await call('memory_search', { query: content });
  check(found.includes('[#' + match[1] + ' ') && found.includes(content), 'MCP memory readback failed');
  return Number(match[1]);
}
async function hostMemory(s, proof) {
  const key = s.keys[1];
  const content = 'club' + nonce();
  const id = await mcp(s, proof, 'qq', key, call => remember(call, content));
  proof.independentSideEffects.consoleMemory = await verifyMemory(s, key, content, id);
  await mcp(s, proof, 'host', null, async call => {
    const { counter } = await world(s);
    const result = JSON.parse(await call('snowluma_status'));
    check(result.reachable === true && result.online === true && result.user_id === s.bot &&
      result.nickname === s.nickname, 'Host probe did not identify the bot');
    const { events } = await world(s, { since: counter });
    const receipt = events.find(e => e.kind === 'login' && e.method === 'GET');
    check(receipt, 'Missing gateway GET receipt');
    proof.independentSideEffects.host = receipt;
  });
  await mcp(s, proof, 'search', null);
}
async function withPeer(s, proof, mode, work) {
  const dir = path.join(s.runDir, 'peer-' + randomUUID());
  const dest = path.join(s.evidenceDir, proof.feature, path.basename(dir));
  let peer;
  try {
    peer = await launch({ cli: s.cli, commit: s.commit, 'run-dir': dir, 'evidence-dir': dest }, true, mode);
    check(peer.runId !== s.runId && peer.owner !== s.owner && peer.port !== s.port &&
      peer.processes.live.pid !== s.processes.live.pid && peer.executableSha256 === s.executableSha256 &&
      peer.keys[0] === s.keys[0] && session(peer, peer.keys[0]) !== session(s, s.keys[0]), 'Peer identity collision');
    proof.observed.peer = { runId: peer.runId, mode, port: peer.port };
    await work(peer);
    await doctor(peer);
  } finally {
    if (!peer && fs.existsSync(path.join(dir, 'state.json'))) peer = load(path.join(dir, 'state.json'));
    if (peer) proof.independentSideEffects.peerCleanup = await cleanup(peer);
  }
}
async function discovery(s, proof) {
  const key = s.keys[0];
  const denied = 'group:' + (s.group + 1);
  async function unavailable(call, name) {
    check(await call(name, {}, true) === 'MCP error -32602: Tool ' + name + ' not found', 'Wrong refusal for ' + name);
  }
  await mcp(s, proof, 'qq', key, async call => {
    const { counter } = await world(s);
    const login = JSON.parse(await call('qq_status'));
    check(Number(login.user_id) === s.bot && login.online === true, 'Missing QQ identity');
    const receipt = (await world(s, { since: counter })).events.find(e => e.kind === 'login' && e.method === 'POST');
    check(receipt, 'Missing QQ status POST');
    proof.independentSideEffects.status = receipt;
    await unavailable(call, 'qq_send_message');
    await unavailable(call, 'settings_set');
  });
  await mcp(s, proof, 'qq', denied, call => unavailable(call, 'qq_status'));
  await withPeer(s, proof, 'mimic', async peer => {
    const { counter } = await world(peer);
    await mcp(peer, proof, 'qq', key, async call => {
      for (const name of ['qq_send_voice', 'qq_send_sticker', 'qq_send_private_message']) await unavailable(call, name);
    });
    await mcp(peer, proof, 'qq', peer.keys[1], call => unavailable(call, 'qq_send_group_message'));
    check(!(await world(peer, { since: counter })).events.some(e => e.kind === 'send'), 'Refusal leaked a send');
  });
}
async function isolation(s, proof) {
  await withPeer(s, proof, 'chatonly', async peer => {
    const key = s.keys[0];
    const a = 'alpha' + nonce();
    const b = 'beta' + nonce();
    await mcp(s, proof, 'qq', key, async callA => {
      const id = await remember(callA, a);
      await mcp(peer, proof, 'qq', key, async callB => {
        check(!(await callB('memory_search', { query: a })).includes(a), 'Peer read first fact');
        const refused = await callB('memory_forget', { id }, true);
        check(refused.includes('无权操作该条目'), 'Wrong cross-root deletion refusal');
        const mismatch = await callB('memory_search', { query: a, token: session(s, key) }, true);
        check(mismatch === '工具会话与当前会话不符', 'Crossed session accepted');
        const local = await remember(callB, b);
        proof.independentSideEffects.second = await verifyMemory(peer, key, b, local);
      });
      // When FTS misses, memory::search falls back to returning the instance's own recent entries.
      const fromA = await callA('memory_search', { query: b });
      check(!fromA.includes(b), 'Peer write crossed roots');
      const apiFromA = await api(s, '/api/memory/search?key=' + encodeURIComponent(key) + '&query=' + b, key);
      check((apiFromA.memories ?? []).every(m => m.content !== b), 'Peer write leaked into primary console search');
      proof.independentSideEffects.first = await verifyMemory(s, key, a, id);
    });
  });
}

async function inject(s, text, reply, privateOwner = false) {
  const user_id = privateOwner ? s.owner : 10001;
  const message_id = randomInt(100000, 2 ** 30);
  const event = { time: Math.floor(Date.now() / 1000), post_type: 'message', self_id: s.bot, user_id,
    message_type: privateOwner ? 'private' : 'group', sub_type: privateOwner ? 'friend' : 'normal',
    ...(privateOwner ? {} : { group_id: s.group }), message_id, sender: { user_id, nickname: 'FixtureMember', role: 'member' },
    raw_message: text, message: [{ type: 'text', data: { text } }] };
  const { counter } = await world(s);
  const w = await world(s, { event, reply, since: counter });
  const ingress = w.events.find(e => e.kind === 'ingress' && e.id === message_id);
  check(w.connections === 1 && ingress?.recipients === 1, 'Inbound was not delivered to one bridge');
  return ingress;
}
async function trace(s, ingress, reply, group) {
  const { events } = await world(s, { since: ingress.seq });
  const sends = events.filter(e => e.kind === 'send');
  const models = events.filter(e => e.kind === 'model');
  check(sends.length === 1 && sends[0].digest === hash(reply) &&
    sends[0].name === (group ? 'send_group_msg' : 'send_private_msg') &&
    sends[0].target === (group ? s.group : s.owner), 'Wrong send count, destination or text');
  if (group) {
    check(models.length === 1 && models[0].matched && models[0].expectedModel && models[0].inputId === ingress.id &&
      models[0].count > 0 && models[0].seq < sends[0].seq, 'Model did not receive fresh input exactly once');
  } else check(!models.length, 'Command reached model');
  return [ingress, ...events];
}
async function waitSend(s, ingress) {
  await until(async () => (await world(s, { since: ingress.seq })).events.some(e => e.kind === 'send'),
    'No outbound action after ingress', 45000);
}

async function chat(s, proof) {
  const tag = 'probe' + nonce();
  const text = 'Please answer ' + tag;
  const reply = 'Acknowledged ' + tag;
  const ingress = await inject(s, text, reply);
  await waitSend(s, ingress);
  const events = await trace(s, ingress, reply, true);
  const send = events.find(e => e.kind === 'send');
  proof.observed.events = events;
  await mcp(s, proof, 'qq', s.keys[0], async call => {
    await until(async () => {
      const packet = JSON.parse(await call('history_lookup', { keyword: tag }));
      check(Array.isArray(packet.messages), 'Invalid history packet');
      if (packet.messages.length < 2) return false;
      const incoming = packet.messages.find(m => m.direction === 'inbound' && Number(m.messageId) === ingress.id);
      const outgoing = packet.messages.find(m => m.direction === 'outbound' && Number(m.messageId) === send.message_id);
      check(packet.messages.length === 2 && incoming?.text.includes(text) && outgoing?.text === reply &&
        incoming.seq > 0 && outgoing.seq > incoming.seq, 'Missing ordered, confirmed chat history');
      proof.independentSideEffects.history = { inbound: incoming.seq, outbound: outgoing.seq };
      return true;
    }, 'History did not persist both messages', 8000);
  });
  await trace(s, ingress, reply, true);
}
async function commands(s, proof) {
  const log = plain(path.join(s.runDir, 'live.log'));
  const role = plain(file(s, 'data/current-role.json'));
  const current = () => fs.existsSync(role) ? read(role).mode : 'active';
  check(current() === 'active', 'Expected active chat baseline');
  const offset = fs.statSync(log).size;
  const rejected = await inject(s, '/silent');
  await until(() => fs.readFileSync(log).subarray(offset).toString().includes('忽略（member-slash）'),
    'No fresh member slash refusal');
  const after = await world(s, { since: rejected.seq });
  check(current() === 'active' && !after.events.some(e => ['model', 'send'].includes(e.kind)), 'Member command took effect');
  proof.observed.refusal = { ingress: rejected, reason: 'member-slash' };
  proof.observed.events = [];
  proof.independentSideEffects.modes = [];
  for (const [cmd, mode, reply] of [
    ['/silent', 'silent', '静默模式已启用：非管理员群友消息将忽略，仅回应管理员。'],
    ['/active', 'active', '静默模式已取消，恢复正常发言。'],
  ]) {
    const ingress = await inject(s, cmd, null, true);
    await waitSend(s, ingress);
    proof.observed.events.push(...await trace(s, ingress, reply, false));
    check(fs.existsSync(role) && current() === mode, 'Role state did not converge');
    proof.independentSideEffects.modes.push(mode);
  }
}

const scripts = new Map([
  ['mcp-host-and-memory', [hostMemory, 'Three stdio services, memory_write, memory_search, snowluma_status',
    'Exact menus, new fact via console and authenticated bot login GET']],
  ['mcp-qq-discovery', [discovery, 'tools/list, qq_status and disallowed calls in bound profiles',
    'Exact Chat and Mimic subsets, absent admission, disabled and wrong-scope refusals']],
  ['chatonly-live-turn', [chat, 'Group WS message through model to send_group_msg',
    'One matching model request and reply with ordered history IDs']],
  ['qq-admin-and-recovery-commands', [commands, 'Member /silent then owner-private /silent and /active',
    'Member slash ignored, two exact owner acknowledgements and persisted mode transitions']],
  ['two-instance-isolation', [isolation, 'Interleaved MCP write, read and forget in separate roots',
    'Each console sees its own fact, cross-read and deletion denied, peer removed']],
]);

export async function drive(s, feature) {
  check(/^[a-z][a-z0-9-]+$/.test(feature) &&
    fs.existsSync(new URL('../features/' + feature + '.md', import.meta.url)), 'Unknown feature');
  const [run, action, expected] = scripts.get(feature) ?? [null, 'Manual recipe', 'Follow feature guide'];
  const { runId, commit, executableSha256, platform, fixtureProfile } = s;
  const proof = { runId, commit, executableSha256, platform,
    fixtureProfile: feature === 'two-instance-isolation' ? 'multi-instance' : fixtureProfile,
    feature, action, expected, observed: { children: [] }, independentSideEffects: {},
    standInBoundaries: ['Loopback OneBot and scripted models only', 'No public search, billing or real speech'],
    status: 'not-run', reason: run ? 'Drive interrupted before completion' : 'Manual fixture and observations required' };
  const pathName = feature + '/proof.json';
  evidence(s, pathName, proof);
  if (!run) { process.exitCode = 2; return proof; }
  try {
    await doctor(s);
    await run(s, proof);
    await doctor(s);
    check(Object.keys(proof.independentSideEffects).length > 0, 'Missing independent observation');
    proof.status = 'pass';
    delete proof.reason;
    return proof;
  } catch (e) {
    proof.status = e.blocked ? 'blocked' : 'fail';
    proof.reason = reason(e);
    throw e;
  } finally { evidence(s, pathName, proof); }
}
