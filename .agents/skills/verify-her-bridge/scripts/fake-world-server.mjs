import http from 'node:http';
import { once } from 'node:events';
import { startFakeWorld } from '../../../../her/tests/fixtures/fake-world.mjs';
import { read, write, hash } from './safety.mjs';

const { runId, control, gateway, modelKey, bot, nickname, group, owner } = read('world-input.json');
const login = { user_id: bot, nickname };
const errors = [];
let pending;
let counter = 0;
const events = [];
function record(kind, fields) {
  events.push({ seq: ++counter, kind, ...fields });
  if (events.length > 500) events.shift();
}
const world = await startFakeWorld({ scenario: {
  selfId: bot, selfNickname: nickname, onebotTokens: { ws: gateway, http: gateway },
  model: { replyForPrompt: () => ({ text: pending?.reply ?? '[SILENT]' }) },
} });
const ws = Number(new URL(world.onebotWs).port);
const chat = Number(new URL(world.model).port);
const seconds = () => Math.floor(Date.now() / 1000);
function heartbeat() {
  return world.pushInbound({ time: seconds(), self_id: bot, post_type: 'meta_event',
    meta_event_type: 'heartbeat', interval: 10000, status: { online: true, good: true } });
}
let loginSeen = false;
let opened = 0;
function recordSend(name, params, transport, message_id = null) {
  const segments = params.message;
  const text = Array.isArray(segments) ? segments.map(s => s?.type === 'text' ? s.data?.text : '[segment]').join('')
    : String(segments ?? '');
  record('send', { name, transport, target: Number(params.group_id ?? params.user_id), digest: hash(text), message_id });
}
function collect() {
  for (const e of world.log.splice(0)) {
    if (e.kind === 'ws-open') opened++;
    if (e.kind === 'action' && e.action === 'get_login_info' && !e.transport) loginSeen = true;
    if (e.kind === 'action' && typeof e.action === 'string' && e.action.startsWith('send_')) {
      recordSend(e.action, e.params, e.transport ?? 'ws');
    }
    if (e.kind.endsWith('refused')) errors.push('gateway refusal');
  }
}
setInterval(() => { collect(); heartbeat(); }, 10000);

function send(res, data, status = 200, type = 'application/json') {
  const bytes = Buffer.isBuffer(data) ? data : Buffer.from(JSON.stringify(data));
  res.writeHead(status, { 'Content-Type': type, 'Content-Length': bytes.length, Connection: 'close' });
  res.end(bytes);
}
function wav() {
  const b = Buffer.alloc(44 + 32000);
  b.write('RIFF'); b.writeUInt32LE(b.length - 8, 4); b.write('WAVEfmt ', 8);
  b.writeUInt32LE(16, 16); b.writeUInt16LE(1, 20); b.writeUInt16LE(1, 22);
  b.writeUInt32LE(16000, 24); b.writeUInt32LE(32000, 28); b.writeUInt16LE(2, 32);
  b.writeUInt16LE(16, 34); b.write('data', 36); b.writeUInt32LE(b.length - 44, 40);
  return b;
}
function model(req, res, raw, body) {
  const responses = req.url === '/v1/responses';
  const messages = responses ? body.input : body.messages;
  const matched = Boolean(pending && Array.isArray(messages) &&
    messages.some(m => m.role === 'user' && JSON.stringify(m.content).includes(pending.text)));
  record('model', { matched, route: req.url, count: Array.isArray(messages) ? messages.length : 0,
    expectedModel: body.model === 'fixture-chat', inputId: matched ? pending.id : null });
  if (!responses) {
    const upstream = http.request({ host: '127.0.0.1', port: chat, method: 'POST', path: req.url,
      headers: { 'content-type': 'application/json', 'content-length': raw.length }, agent: false }, reply => {
      res.writeHead(reply.statusCode, reply.headers);
      reply.pipe(res);
    });
    upstream.on('error', () => { errors.push('model unavailable'); res.destroy(); });
    upstream.end(raw);
    return;
  }
  const text = pending?.reply ?? '[SILENT]';
  const item = { type: 'message', role: 'assistant', id: 'answer', status: 'completed',
    content: [{ type: 'output_text', text }] };
  const response = { id: 'fixture', model: body.model, status: 'completed', output: [item],
    usage: { input_tokens: 10, output_tokens: 5, total_tokens: 15 } };
  if (body.stream === false) return send(res, response);
  const frames = [{ type: 'response.output_text.delta', delta: text, output_index: 0, item_id: item.id },
    { type: 'response.completed', response }];
  send(res, Buffer.from(frames.map(f => 'data: ' + JSON.stringify(f) + '\n\n').join('')), 200, 'text/event-stream');
}
function action(name, params, method) {
  if (name === 'get_login_info') {
    record('login', { method });
    return login;
  }
  if (name === 'get_status') return { online: true, good: true };
  if (name === 'get_group_list') return [{ group_id: group, group_name: 'Fixture' }];
  if (name === 'get_group_member_info') return { user_id: params.user_id, card: nickname, role: 'member', shut_up_timestamp: 0 };
  if (name === 'get_group_info') return { group_id: group, group_name: 'Fixture', group_all_shut: 0 };
  if (name === 'get_group_member_list') return [{ user_id: owner, nickname: 'Owner' }];
  if (name.endsWith('_msg_history')) return { messages: [] };
  if (name === 'fetch_custom_face_detail') return [];
  if (name.startsWith('send_')) {
    const message_id = 50000 + counter;
    recordSend(name, params, 'http', message_id);
    return { message_id };
  }
  return {};
}
async function handle(req, res) {
  const chunks = [];
  let size = 0;
  for await (const c of req) {
    size += c.length;
    if (size > 16 << 20) return send(res, {}, 413);
    chunks.push(c);
  }
  const raw = Buffer.concat(chunks);
  const json = () => raw.length ? JSON.parse(raw.toString()) : {};
  collect();
  if (req.url === '/control') {
    if (req.headers['x-bridge-control'] !== control || req.method !== 'POST') return send(res, {}, 403);
    const input = json();
    if (input.event) {
      const e = input.event;
      pending = input.reply ? { text: e.raw_message, id: e.message_id, reply: input.reply } : null;
      const recipients = world.pushInbound(e);
      record('ingress', { id: e.message_id, recipients });
    }
    return send(res, { runId, pid: process.pid, ports: { front: server.address().port, ws, chat },
      opened, loginSeen, connections: heartbeat(), errors, counter, events: events.filter(e => e.seq > input.since) });
  }
  if (req.url === '/v1/health') return send(res, { ok: true, ready: true });
  if (['/health', '/healthz', '/v1/models'].includes(req.url)) return send(res, { ok: true, data: [{ id: 'fixture-chat' }] });
  if (req.url === '/tts') return send(res, wav(), 200, 'audio/wav');
  if (req.url === '/v1/transcribe') return send(res, { ok: true, text: 'fixture speech', events: [] });
  if (['/v1/chat/completions', '/v1/responses'].includes(req.url)) {
    if (req.headers.authorization !== 'Bearer ' + modelKey) {
      errors.push('model authentication');
      return send(res, {}, 401);
    }
    return model(req, res, raw, json());
  }
  if (req.headers.authorization !== 'Bearer ' + gateway) return send(res, {}, 401);
  const data = action(req.url.slice(1).split('?')[0], json(), req.method);
  send(res, { status: 'ok', retcode: 0, data });
}
const server = http.createServer((req, res) => handle(req, res).catch(() => {
  errors.push('invalid request');
  if (!res.headersSent) send(res, {}, 400);
  else res.destroy();
}));
server.listen(0, '127.0.0.1');
await once(server, 'listening');
write('world-ready.json', { runId, pid: process.pid, ports: { front: server.address().port, ws, chat } });
