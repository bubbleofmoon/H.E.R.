import fs from 'node:fs';
import path from 'node:path';
import net from 'node:net';
import http from 'node:http';
import { once } from 'node:events';
import { isDeepStrictEqual } from 'node:util';
import {
  check, Blocked, Failure, reason, launch, load, verify, cleanup, host, hash, manifest, safe, write, windows,
} from './runtime.mjs';
import { installer } from './installer.mjs';

const ready = { ok: true, ready: true, status: 'ok' };
const healthPath = '/v1/health';
const transcribe = '/v1/transcribe';
const maxBytes = 4 * 1024 * 1024;
const limit = 16 * 1024;
const post = 'POST ' + transcribe + ' HTTP/1.1\r\n';
const drives = new Map([
  ['health-and-tcp-limits', limits],
  ['transcribe-error-contracts', errors],
  ['transcribe-offline-model', offline],
  ['installer-offline-contract', installer],
]);

function parseBody(status, headers, bytes) {
  check(bytes.length <= limit && headers['content-type'] === 'application/json' &&
    headers['content-length'] === String(bytes.length) && headers.connection === 'close', 'Invalid JSON response framing');
  const body = JSON.parse(new TextDecoder('utf-8', { fatal: true }).decode(bytes));
  check(body && typeof body === 'object' && !Array.isArray(body), 'Expected JSON object');
  return { status, body, bytes: bytes.length };
}
async function collect(stream, max) {
  const chunks = [];
  let length = 0;
  for await (const chunk of stream) {
    length += chunk.length;
    check(length <= max, 'Response exceeds cap');
    chunks.push(chunk);
  }
  return Buffer.concat(chunks);
}
async function request(s, method, route, data, type = 'application/octet-stream') {
  const headers = data === undefined ? {} : { 'Content-Length': data.length, 'Content-Type': type };
  const req = http.request({ host, port: s.port, method, path: route, agent: false, headers,
    signal: AbortSignal.timeout(30000) });
  const response = once(req, 'response');
  req.end(data);
  const [res] = await response;
  req.on('error', error => res.destroy(error));
  return parseBody(res.statusCode, res.headers, await collect(res, limit));
}
async function rawResponse(socket) {
  const bytes = await collect(socket, limit + 1024);
  const end = bytes.indexOf('\r\n\r\n');
  check(end > 0, 'Missing HTTP header separator');
  const [line, ...fields] = bytes.subarray(0, end).toString('ascii').split('\r\n');
  const status = /^HTTP\/1\.1 (\d{3}) /.exec(line);
  check(status, 'Malformed status line');
  const headers = Object.fromEntries(fields.map(field => {
    const colon = field.indexOf(':');
    check(colon > 0, 'Malformed response header');
    return [field.slice(0, colon).toLowerCase(), field.slice(colon + 1).trim()];
  }));
  return parseBody(Number(status[1]), headers, bytes.subarray(end + 4));
}
function client(s) {
  const socket = net.connect({ host, port: s.port });
  socket.setTimeout(16000, () => socket.destroy(new Failure('Raw TCP response timeout')));
  return socket;
}
async function raw(s, data) {
  const socket = client(s);
  try {
    await once(socket, 'connect');
    socket.end(data);
    return await rawResponse(socket);
  } finally { socket.destroy(); }
}
async function expect(actions, action, send, status, body, input = {}) {
  const event = { action, ...input, expected: { status, body: body || 'structured transcript' } };
  actions.push(event);
  const start = performance.now();
  const reply = await send();
  event.elapsedMs = performance.now() - start;
  event.observed = { status: reply.status, bytes: reply.bytes };
  const exact = body && isDeepStrictEqual(reply.body, body);
  if (exact) event.observed.body = body;
  else event.observed.bodySha256 = hash(JSON.stringify(reply.body));
  check(reply.status === status && (!body || exact), action + ' unexpected status or body (HTTP ' + reply.status + ')');
  return reply.body;
}
function health(s, actions = []) {
  return expect(actions, 'GET ' + healthPath, () => request(s, 'GET', healthPath), 200, ready);
}
async function inspect(s, actions = [], installerOnly = false) {
  verify(s, !installerOnly);
  return { pid: s.pid, creationTime: s.creationTime, port: s.port, profile: s.profile,
    modelReady: Boolean(s.pid && s.profile === 'sherpa'), model: s.model, listenerOwned: Boolean(s.pid),
    health: s.pid ? await health(s, actions) : null };
}
async function doctor(s) {
  const file = path.join(s.evidenceDir, 'doctor.json');
  try {
    const result = { ...manifest(s), ...await inspect(s), status: 'pass' };
    write(file, result);
    return result;
  } catch (e) {
    write(file, { ...manifest(s), status: verdict(e), detail: reason(e) });
    throw e;
  }
}
async function workers(s, actions) {
  // Open idle sockets in acceptance order. The busy branch replies before reading any bytes.
  const sockets = [];
  const replies = [];
  try {
    for (let n = 0; n < 17; n++) {
      const socket = client(s);
      sockets.push(socket);
      await once(socket, 'connect');
      const start = performance.now();
      replies.push(rawResponse(socket).then(reply => ({ reply, ms: performance.now() - start }), error => ({ error })));
    }
    const busy = await replies.pop();
    if (busy.error) throw busy.error;
    await expect(actions, '17th idle TCP connection', () => busy.reply, 503, { error: 'busy' }, { socketMs: busy.ms });
    const timeouts = await Promise.all(replies);
    for (const { reply, error, ms } of timeouts) {
      if (error) throw error;
      await expect(actions, 'idle TCP deadline', () => reply, 408, { error: 'request_timeout' }, { socketMs: ms });
      check(ms >= 9000 && ms < 16000, 'Unexpected socket deadline');
    }
  } finally { for (const socket of sockets) socket.destroy(); }
}
async function limits(s, actions) {
  await health(s, actions);
  for (const [method, route, code, error] of [
    ['GET', '/v1/missing', 404, 'not_found'], ['POST', '/v1/shutdown', 404, 'not_found'],
    ['POST', healthPath, 405, 'method_not_allowed'], ['GET', transcribe, 405, 'method_not_allowed'],
  ]) await expect(actions, method + ' ' + route, () => request(s, method, route), code, { error });
  for (const [data, code, error] of [
    ['GET /', 400, 'incomplete_request'],
    ['oops\r\n\r\n', 400, 'bad_request_line'],
    [Buffer.from([255, 13, 10, 13, 10]), 400, 'invalid_utf8'],
    ['GET / HTTP/2\r\n\r\n', 400, 'unsupported_http_version'],
    ['GET / HTTP/1.1\r\nbroken\r\n\r\n', 400, 'malformed_header'],
    [Buffer.alloc(8192, 65), 431, 'headers_too_large'],
    [post + 'Content-Length: ' + (maxBytes + 1) + '\r\n\r\n', 413, 'payload_too_large'],
    [post + 'Content-Length: ' + maxBytes + '\r\n\r\n', 400, 'incomplete_body'],
  ]) await expect(actions, 'TCP ' + error, () => raw(s, data), code, { error },
    { inputBytes: data.length, inputSha256: hash(data), request: typeof data === 'string' ? data : 'binary' });
  await workers(s, actions);
  await health(s, actions);
}

function wav() {
  // 100 ms of mono signed 16-bit silence at 16 kHz.
  const buffer = Buffer.alloc(44 + 3200);
  buffer.write('RIFF');
  buffer.writeUInt32LE(buffer.length - 8, 4);
  buffer.write('WAVEfmt ', 8);
  buffer.writeUInt32LE(16, 16);
  buffer.writeUInt16LE(1, 20);
  buffer.writeUInt16LE(1, 22);
  buffer.writeUInt32LE(16000, 24);
  buffer.writeUInt32LE(32000, 28);
  buffer.writeUInt16LE(2, 32);
  buffer.writeUInt16LE(16, 34);
  buffer.write('data', 36);
  buffer.writeUInt32LE(buffer.length - 44, 40);
  return buffer;
}
function silk() {
  // Fifty zero-length SILK packets invoke the real decoder's loss concealment for one second.
  return Buffer.concat([Buffer.from('\x02#!SILK_V3'), Buffer.alloc(100), Buffer.from([255, 255])]);
}
function submit(s, actions, data, type, status, error) {
  return expect(actions, 'POST ' + transcribe, () => request(s, 'POST', transcribe, data, type),
    status, error ? { error } : null, { type, inputBytes: data.length, inputSha256: hash(data) });
}
async function errors(s, actions) {
  for (const [headers, code, error] of [
    ['', 411, 'length_required'],
    ['Transfer-Encoding: chunked\r\n', 400, 'chunked_not_supported'],
    ['Content-Length: x\r\n', 400, 'invalid_content_length'],
    ['Content-Length: 1\r\nContent-Length: 2\r\n', 400, 'conflicting_content_length'],
    ['Content-Length: 5\r\n', 400, 'incomplete_body'],
  ]) await expect(actions, 'TCP POST ' + transcribe, () => raw(s, post + headers + '\r\n'), code, { error }, { headers });
  await submit(s, actions, Buffer.alloc(0), 'application/octet-stream', 400, 'empty_body');
  for (const [bytes, type] of [
    [Buffer.from('bad audio'), 'application/octet-stream'],
    [Buffer.from('#!SILK_V3\x05'), 'application/octet-stream'],
    [Buffer.from('{'), 'application/json'],
    [Buffer.from('--fixture\r\n'), 'multipart/form-data; boundary=fixture'],
    [wav(), 'audio/wav'],
  ]) await submit(s, actions, bytes, type, 400, 'invalid_silk');
  if (s.profile === 'http-component') await submit(s, actions, silk(), 'application/octet-stream', 503, 'engine_unavailable');
  await health(s, actions);
}
async function offline(s, actions) {
  if (s.profile !== 'sherpa' || s.model.missing || !s.pid) throw new Blocked(s.detail || 'Sherpa model missing');
  await submit(s, actions, wav(), 'audio/wav', 400, 'invalid_silk');
  const body = await submit(s, actions, silk(), 'application/octet-stream', 200);
  const emotions = ['HAPPY', 'SAD', 'ANGRY', 'NEUTRAL', 'FEARFUL', 'DISGUSTED', 'SURPRISED'];
  const events = ['Laughter', 'Applause', 'Cry', 'BGM', 'Cough', 'Sneeze', 'Breath'];
  check(Object.keys(body).every(k => ['text', 'emotion', 'events'].includes(k)) && typeof body.text === 'string' &&
    (!('emotion' in body) || emotions.includes(body.emotion)) &&
    (!('events' in body) || (Array.isArray(body.events) && body.events.length > 0 && body.events.length <= 8 &&
      new Set(body.events).size === body.events.length && body.events.every(e => events.includes(e)))), 'Invalid transcript schema');
  const event = actions.at(-1);
  check(event.elapsedMs > 0 && event.elapsedMs <= 30000, 'Transcription exceeded client deadline');
  Object.assign(event.observed, { textLength: body.text.length, emotion: body.emotion, events: body.events });
}

function verdict(e) { return e instanceof Blocked ? 'blocked' : 'fail'; }
async function drive(s, feature) {
  check(drives.has(feature), 'Unknown feature');
  const dir = safe(path.join(s.evidenceDir, feature));
  fs.mkdirSync(dir, { recursive: true, mode: 0o700 });
  const save = (name, data) => write(path.join(dir, name), data);
  const actions = [];
  const installerOnly = feature === 'installer-offline-contract';
  const effects = {};
  const proof = { ...manifest(s), feature, status: 'fail',
    boundary: installerOnly ? 'Installer source and offline refusal only, no successful install' :
      feature === 'transcribe-offline-model' ? 'Requires real Sherpa, synthetic SILK cannot establish speech accuracy' :
      !s.pid ? 'No live listener, HTTP checks unavailable' :
      s.profile === 'http-component' ? 'Live her_voice server with a refusing engine' : 'Loopback synthetic traffic only' };
  save('proof.json', { ...proof, reason: 'Drive interrupted before completion' });
  let before, after, error;
  try {
    before = await inspect(s, actions, installerOnly);
    await drives.get(feature)(s, actions, effects);
  } catch (e) { error = e; }
  try {
    after = await inspect(s, actions, installerOnly);
    if (before) check(isDeepStrictEqual(before, after), 'Server state changed');
  } catch (e) { if (!error || !(e instanceof Blocked)) error = e; }
  if (error) actions.push({ status: verdict(error), reason: reason(error) });
  proof.status = error ? verdict(error) : 'pass';
  proof.detail = error ? reason(error) : s.detail;
  proof.actions = actions.length;
  proof.healthRechecked = Boolean(after?.health);
  save('before.json', before ?? { unavailable: true });
  save('after.json', after ?? { unavailable: true });
  save('side-effects.json', { ...effects, sameListenerAndHealth: Boolean(before?.health && isDeepStrictEqual(before, after)) });
  save('actions.jsonl', actions.map(a => JSON.stringify(a) + '\n').join(''));
  save('proof.json', proof);
  return proof;
}

async function main([command, ...args]) {
  if (!windows && process.platform !== 'linux') throw new Blocked('Requires Windows or Linux');
  check(Number(process.versions.node.split('.')[0]) >= 20, 'Requires Node 20 or later');
  check(['launch', 'doctor', 'drive', 'cleanup'].includes(command), 'Expected launch, doctor, drive or cleanup');
  const allowed = command === 'launch' ? ['bin', 'run-dir', 'evidence-dir', 'state', 'model-dir', 'commit', 'http-bin', 'cli']
    : command === 'drive' ? ['state', 'feature'] : ['state'];
  const opts = Object.create(null);
  for (let i = 0; i < args.length; i += 2) {
    const key = args[i].slice(2);
    const value = args[i + 1];
    check(args[i].startsWith('--') && allowed.includes(key) && !opts[key] && value && !value.startsWith('--'),
      'Unknown, missing or duplicate option');
    opts[key] = value;
  }
  if (command === 'launch') return launch(opts, health);
  const state = load(opts.state);
  if (command === 'doctor') return doctor(state);
  if (command === 'cleanup') return cleanup(state);
  return drive(state, opts.feature);
}

try {
  const result = await main(process.argv.slice(2));
  console.log(JSON.stringify(result));
  process.exitCode = result.status === 'pass' ? 0 : result.status === 'blocked' ? 2 : 1;
} catch (e) {
  console.error(JSON.stringify({ status: verdict(e), detail: reason(e) }));
  process.exitCode = e instanceof Blocked ? 2 : 1;
}
