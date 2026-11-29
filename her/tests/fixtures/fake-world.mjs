// Fake external world for Rust process integration tests. The Rust bridge talks to these loopback servers over real sockets. Everything
// is synthetic: fixed inbound events, scripted model responses, and a log of every request in arrival order.
import http from 'node:http';
import crypto from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';

const WS_GUID = '258EAFA5-E914-47DA-95CA-C5AB0DC85B11';

// ---- minimal RFC6455 server side -------------------------------------------
function wsAccept(req, socket) {
  const key = req.headers['sec-websocket-key'];
  const accept = crypto.createHash('sha1').update(key + WS_GUID).digest('base64');
  socket.write(`HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: ${accept}\r\n\r\n`);
}

function wsSend(socket, text) {
  const data = Buffer.from(text, 'utf8');
  let header;
  if (data.length < 126) {
    header = Buffer.from([0x81, data.length]);
  } else if (data.length < 65536) {
    header = Buffer.alloc(4);
    header[0] = 0x81;
    header[1] = 126;
    header.writeUInt16BE(data.length, 2);
  } else {
    header = Buffer.alloc(10);
    header[0] = 0x81;
    header[1] = 127;
    header.writeBigUInt64BE(BigInt(data.length), 2);
  }
  socket.write(Buffer.concat([header, data]));
}

/** Sends a close frame with `code` (RFC6455 control frame), then ends the socket. */
function wsClose(socket, code) {
  const frame = Buffer.alloc(4);
  frame[0] = 0x88;
  frame[1] = 2;
  frame.writeUInt16BE(code, 2);
  socket.write(frame);
  socket.end();
}

/** Parses masked client frames; calls onText(string) for each complete text frame. */
function wsReader(socket, onText, onClose) {
  let buf = Buffer.alloc(0);
  socket.on('data', (chunk) => {
    buf = Buffer.concat([buf, chunk]);
    for (;;) {
      if (buf.length < 2) return;
      const op = buf[0] & 0x0f;
      let len = buf[1] & 0x7f;
      const masked = (buf[1] & 0x80) !== 0;
      let off = 2;
      if (len === 126) {
        if (buf.length < 4) return;
        len = buf.readUInt16BE(2);
        off = 4;
      } else if (len === 127) {
        if (buf.length < 10) return;
        len = Number(buf.readBigUInt64BE(2));
        off = 10;
      }
      const maskLen = masked ? 4 : 0;
      if (buf.length < off + maskLen + len) return;
      const mask = masked ? buf.subarray(off, off + 4) : null;
      const payload = Buffer.from(buf.subarray(off + maskLen, off + maskLen + len));
      if (mask) for (let i = 0; i < payload.length; i += 1) payload[i] ^= mask[i % 4];
      buf = buf.subarray(off + maskLen + len);
      if (op === 0x8) {
        onClose();
        socket.end();
        return;
      }
      if (op === 0x1) onText(payload.toString('utf8'));
    }
  });
  socket.on('close', onClose);
  socket.on('error', onClose);
  // A killed client sends FIN on Linux (RST on Windows); the upgraded socket is half-open until it answers.
  socket.on('end', () => { onClose(); socket.end(); });
}

function extractMessagesText(messages) {
  if (!Array.isArray(messages)) return '';
  return messages.map((msg) => {
    const content = msg?.content;
    if (typeof content === 'string') return content;
    if (Array.isArray(content)) return content.map((part) => (typeof part === 'string' ? part : part?.text ?? '')).join('');
    return '';
  }).join('\n');
}

function writeModelSuccess(req, res, model, reply) {
  const text = reply?.text ?? 'synthetic reply';
  const stream = reply?.stream !== false;
  if (stream) {
    res.writeHead(200, { 'content-type': 'text/event-stream', 'cache-control': 'no-cache', connection: 'close' });
    const chunk1 = JSON.stringify({
      id: 'chatcmpl-fixture',
      object: 'chat.completion.chunk',
      model,
      choices: [{ index: 0, delta: { role: 'assistant', content: text }, finish_reason: null }],
    });
    const chunk2 = JSON.stringify({
      id: 'chatcmpl-fixture',
      object: 'chat.completion.chunk',
      model,
      choices: [{ index: 0, delta: {}, finish_reason: 'stop' }],
      usage: { prompt_tokens: 10, completion_tokens: 5, total_tokens: 15 },
    });
    res.write(`data: ${chunk1}\n\n`);
    res.write(`data: ${chunk2}\n\n`);
    res.end('data: [DONE]\n\n');
    return;
  }
  const body = JSON.stringify({
    id: 'chatcmpl-fixture',
    object: 'chat.completion',
    model,
    choices: [{ index: 0, message: { role: 'assistant', content: text }, finish_reason: 'stop' }],
    usage: { prompt_tokens: 10, completion_tokens: 5, total_tokens: 15 },
  });
  res.writeHead(200, { 'content-type': 'application/json', 'content-length': Buffer.byteLength(body) });
  res.end(body);
}

/**
 * Start the fake world. `scenario` is the shared JSON scenario.
 * Returns base URLs, the ordered request log, and close().
 */
export async function startFakeWorld({ scenario }) {
  const log = [];
  const record = (entry) => { log.push({ seq: log.length + 1, ...entry }); };
  const modelFaults = (scenario.model?.faults ?? []).map((f) => ({ ...f, seen: 0, applied: 0 }));
  const onebotFaults = (scenario.onebotFaults ?? []).map((f) => ({ ...f, seen: 0, applied: 0 }));
  let onebotUpgradeFault = null;
  let onebotTokens = scenario.onebotTokens ? { ...scenario.onebotTokens } : null;
  const bearerOf = (req) => String(req.headers.authorization ?? '').replace(/^Bearer\s+/i, '');
  let modelFaultsApplied = 0;

  const matches = (match, args, ctx) => {
    if (match === undefined || match === null) return true;
    if (typeof match === 'function') return Boolean(match(args, ctx));
    for (const [k, v] of Object.entries(match)) {
      if (k === 'textIncludes') { if (!String(ctx.text ?? '').includes(v)) return false; continue; }
      if (args?.[k] !== v) return false;
    }
    return true;
  };
  /** First fault of the list that matches this call and still has budget (`after` skips the first N matches; `times` bounds applications). */
  const pickFault = (faults, target, args, ctx, field = 'action') => {
    for (const f of faults) {
      if ((f[field] !== undefined && f[field] !== target && f[field] !== '*') || !matches(f.match, args, ctx)) continue;
      f.seen += 1;
      if (f.seen <= (f.after ?? 0)) continue;
      if (f.applied >= (f.times ?? Infinity)) continue;
      f.applied += 1;
      return f;
    }
    return null;
  };

  // `scenario.onebotResponder(action, params)` (optional) may return { data, retcode, wording, status } to override
  // the built-in synthetic answers; returning undefined keeps the default. Every action is still recorded.
  const baseActionData = (action, params) => (action === 'get_login_info' ? { user_id: scenario.selfId, nickname: scenario.selfNickname }
    : action === 'set_input_status' ? {}
    : action === 'send_group_msg' ? { message_id: 5000 + log.length }
      : action === 'get_msg' ? { message_id: params?.message_id, message: [] }
        : {});
  const onebotFaultAnswer = (r, echo) => ({ status: r.status ?? (r.retcode ? 'failed' : 'ok'), retcode: r.retcode ?? 0, data: r.data ?? null, wording: r.wording, echo });
  const onebotAnswer = (action, params, echo) => {
    const custom = scenario.onebotResponder?.(action, params);
    if (custom !== undefined) {
      return { status: custom.status ?? 'ok', retcode: custom.retcode ?? 0, data: custom.data ?? null, wording: custom.wording, echo };
    }
    return { status: 'ok', retcode: 0, data: baseActionData(action, params), echo };
  };

  // ---- OneBot (SnowLuma) WS: calls + inbound events -------------------------
  const onebotSockets = new Set();
  const onebotServer = http.createServer((req, res) => {
    const chunks = [];
    req.on('data', (c) => chunks.push(c));
    req.on('end', () => {
      const action = req.url.split('?')[0].replace(/^\//, '');
      if (req.method === 'POST' && /^[a-z_]+$/.test(action)) {
        // OneBot HTTP action (the Rust candidate sends over HTTP): recorded like WS actions.
        let params = {};
        try { params = JSON.parse(Buffer.concat(chunks).toString('utf8') || '{}'); } catch { params = {}; }
        record({ side: 'onebot', kind: 'action', action, params, transport: 'http' });
        if (onebotTokens?.http !== undefined && bearerOf(req) !== onebotTokens.http) {
          record({ side: 'onebot', kind: 'http-refused', action });
          res.writeHead(401, { 'content-type': 'application/json' });
          res.end(JSON.stringify({ status: 'failed', retcode: 1401, data: null, wording: 'unauthorized' }));
          return;
        }
        const fault = onebotFaults.length ? pickFault(onebotFaults, action, params, { action }, 'action') : null;
        const respond = (status, body) => { res.writeHead(status, { 'content-type': 'application/json', 'content-length': Buffer.byteLength(body) }); res.end(body); };
        if (fault) {
          const r = fault.respond ?? {};
          record({ side: 'onebot', kind: 'fault-applied', action, respond: Object.keys(r).join(',') });
          if (r.closeSocket) { req.socket.destroy(); return; }
          if (r.hang) return; // never answered: the caller's own timeout must bound it
          const body = JSON.stringify(r.httpStatus ? { status: 'failed', retcode: r.retcode ?? 1, data: null } : onebotFaultAnswer(r, null));
          if (r.delayMs) setTimeout(() => respond(r.httpStatus ?? 200, body), r.delayMs); else respond(r.httpStatus ?? 200, body);
          return;
        }
        respond(200, JSON.stringify(onebotAnswer(action, params, null)));
        return;
      }
      record({ side: 'onebot', kind: 'http', method: req.method, url: req.url });
      res.writeHead(404, { 'content-type': 'application/json', 'content-length': 2 });
      res.end('{}');
    });
  });
  onebotServer.on('upgrade', (req, socket) => {
    if (onebotUpgradeFault && onebotUpgradeFault.applied < (onebotUpgradeFault.times ?? Infinity)) {
      onebotUpgradeFault.applied += 1;
      const status = onebotUpgradeFault.status ?? 401;
      record({ side: 'onebot', kind: 'onebot-upgrade-refused', status });
      socket.end(`HTTP/1.1 ${status} ${status === 401 ? 'Unauthorized' : 'Refused'}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n`);
      return;
    }
    if (onebotTokens?.ws !== undefined && bearerOf(req) !== onebotTokens.ws) {
      record({ side: 'onebot', kind: 'onebot-upgrade-refused', status: 401, reason: 'token' });
      socket.end('HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n');
      return;
    }
    wsAccept(req, socket);
    onebotSockets.add(socket);
    record({ side: 'onebot', kind: 'ws-open', auth: req.headers.authorization ?? null });
    wsReader(socket, (text) => {
      let msg;
      try { msg = JSON.parse(text); } catch { return; }
      record({ side: 'onebot', kind: 'action', action: msg.action, params: msg.params ?? {} });
      const fault = onebotFaults.length ? pickFault(onebotFaults, msg.action, msg.params ?? {}, { action: msg.action }, 'action') : null;
      if (fault) {
        const r = fault.respond ?? {};
        record({ side: 'onebot', kind: 'fault-applied', action: msg.action, respond: Object.keys(r).join(',') });
        if (r.closeSocket) { socket.destroy(); return; }
        if (r.hang) return;
        const answer = JSON.stringify(onebotFaultAnswer(r, msg.echo));
        if (r.delayMs) setTimeout(() => wsSend(socket, answer), r.delayMs); else wsSend(socket, answer);
        return;
      }
      wsSend(socket, JSON.stringify(onebotAnswer(msg.action, msg.params ?? {}, msg.echo)));
    }, () => onebotSockets.delete(socket));
    // Scripted inbound events are sent after the bridge has connected.
    setTimeout(() => {
      for (const ev of scenario.inbound ?? []) {
        wsSend(socket, JSON.stringify(ev));
        record({ side: 'onebot', kind: 'inbound-sent', message_id: ev.message_id ?? null, group_id: ev.group_id ?? null, user_id: ev.user_id ?? null });
      }
    }, scenario.inboundDelayMs ?? 300);
  });

  // ---- Model (OpenAI-compatible /v1/chat/completions for Harness) -----------
  const modelSockets = new Set();
  const modelServer = http.createServer((req, res) => {
    modelSockets.add(req.socket);
    res.on('close', () => modelSockets.delete(req.socket));
    const chunks = [];
    req.on('data', (c) => chunks.push(c));
    req.on('end', () => {
      let body = {};
      try { body = JSON.parse(Buffer.concat(chunks).toString('utf8') || '{}'); } catch { body = {}; }
      const model = body?.model ?? null;
      const text = extractMessagesText(body?.messages);
      record({ side: 'model', kind: 'request', method: req.method, url: req.url, model, text, stream: body?.stream !== false });
      const fault = modelFaults.length ? pickFault(modelFaults, model, { model }, { model, text }, 'model') : null;
      const sendResult = (r) => {
        if (r.closeSocket) { req.socket.destroy(); return; }
        if (r.hang) return;
        if (r.status && r.status !== 200) {
          const payload = r.body ?? JSON.stringify({ error: { message: 'injected model fault' } });
          res.writeHead(r.status, { 'content-type': 'application/json', 'content-length': Buffer.byteLength(payload) });
          res.end(payload);
          return;
        }
        writeModelSuccess(req, res, model ?? 'fixture', { text: r.text ?? 'synthetic reply', stream: body?.stream !== false });
      };
      if (fault) {
        modelFaultsApplied += 1;
        const r = fault.respond ?? {};
        record({ side: 'model', kind: 'fault-applied', model, respond: Object.keys(r).join(',') });
        if (r.delayMs) setTimeout(() => sendResult(r), r.delayMs); else sendResult(r);
        return;
      }
      const scripted = scenario.model?.replyForPrompt ? scenario.model.replyForPrompt(text, { model, body }) : null;
      const reply = scripted ?? { text: 'synthetic reply' };
      if (reply.delayMs) setTimeout(() => sendResult(reply), reply.delayMs); else sendResult(reply);
    });
  });

  const listen = (server) => new Promise((resolve) => {
    server.listen(0, '127.0.0.1', () => resolve(`127.0.0.1:${server.address().port}`));
  });
  const onebot = await listen(onebotServer);
  const model = await listen(modelServer);
  return {
    onebot: `http://${onebot}`,
    onebotWs: `ws://${onebot}`,
    model: `http://${model}`,
    log,
    addModelFault: (fault) => { modelFaults.push({ ...fault, seen: 0, applied: 0 }); },
    clearModelFaults: () => { modelFaults.length = 0; },
    modelFaultsApplied: () => modelFaultsApplied,
    addOnebotFault: (fault) => { onebotFaults.push({ ...fault, seen: 0, applied: 0 }); },
    clearOnebotFaults: () => { onebotFaults.length = 0; },
    setOnebotTokens: (tokens) => { onebotTokens = tokens ? { ...tokens } : null; },
    setOnebotUpgradeFault: (fault) => { onebotUpgradeFault = fault ? { ...fault, applied: 0 } : null; },
    closeOnebotSockets: ({ code = 1006 } = {}) => {
      const n = onebotSockets.size;
      for (const s of onebotSockets) { if (code === 1006) s.destroy(); else wsClose(s, code); }
      record({ side: 'onebot', kind: 'sockets-closed', code, count: n });
      return n;
    },
    pushInbound: (event) => {
      for (const s of onebotSockets) wsSend(s, JSON.stringify(event));
      record({ side: 'onebot', kind: 'inbound-sent', message_id: event.message_id ?? null, group_id: event.group_id ?? null, user_id: event.user_id ?? null });
      return onebotSockets.size;
    },
    close: () => new Promise((resolve) => {
      for (const s of onebotSockets) s.destroy();
      for (const s of modelSockets) s.destroy();
      let pending = 2;
      const done = () => { pending -= 1; if (pending === 0) resolve(); };
      for (const srv of [onebotServer, modelServer]) {
        srv.close(done);
        srv.closeAllConnections();
      }
    }),
  };
}

// ---- redaction / leak scans ------------------------------------------------------
// Pure helpers: they read a request log or text and report findings; they never change a world.

/** Fixture credentials the harness uses; none of them may appear in a redacted log or an alert. */
export const FIXTURE_TOKENS = ['parity-agent-token', 'parity-onebot-token', 'parity-console-token', 'fixture-harness-key'];

const SECRET_PATTERNS = [
  /dsh-auth-[A-Za-z0-9_-]+(?:=v1\.[A-Za-z0-9_.-]+)?/g, // historic cookie name and value
  /v1\.[A-Za-z0-9_-]{20,}\.[A-Za-z0-9_-]{20,}/g, // signed cookie body.signature
  /tok-(?:group|private)-\d+-[a-z]{8,}/g, // per-conversation agent tokens of mcp-world
  /(?<![A-Za-z0-9])[A-Za-z]:(?:\\|\/(?!\/))[^\s"',;)]+/g, // Windows absolute path (not a URL scheme such as ws://)
  /\/(?:root|home|tmp|usr|var|etc|opt|mnt)\/[^\s"',;)]*/g, // POSIX absolute path
];

/** Returns the secrets, tokens and absolute paths found in `text` (empty array when clean). `extra` adds literal strings to look for. */
export function secretsInText(text, { extra = [] } = {}) {
  const found = [];
  const body = String(text ?? '');
  for (const literal of [...FIXTURE_TOKENS, ...extra]) if (literal && body.includes(literal)) found.push(literal);
  for (const re of SECRET_PATTERNS) for (const m of body.matchAll(re)) found.push(m[0]);
  return found;
}

/** Scans files (or every file below a directory) for secrets. { clean, hits: [{ file, found }], missing: [path] }. */
export function redactedLogHasNoSecrets(paths, { extra = [], maxBytes = 8_000_000 } = {}) {
  const hits = [];
  const missing = [];
  const visit = (p) => {
    let st;
    try { st = fs.statSync(p); } catch { missing.push(p); return; }
    if (st.isDirectory()) { for (const n of fs.readdirSync(p)) visit(path.join(p, n)); return; }
    const fd = fs.openSync(p, 'r');
    try {
      const buf = Buffer.alloc(Math.min(st.size, maxBytes));
      fs.readSync(fd, buf, 0, buf.length, 0);
      const found = secretsInText(buf.toString('utf8'), { extra });
      if (found.length) hits.push({ file: p, found });
    } finally { fs.closeSync(fd); }
  };
  for (const p of Array.isArray(paths) ? paths : [paths]) visit(p);
  return { clean: hits.length === 0, hits, missing };
}

/** Text of an OneBot message parameter (string or segment array). */
export function messageText(message) {
  if (typeof message === 'string') return message;
  if (Array.isArray(message)) return message.map((seg) => (typeof seg === 'string' ? seg : seg?.data?.text ?? '')).join('');
  return '';
}

const INTERNAL_TEXT = /处理出错|模型调用失败|所有候选模型|已自动切到|上次运行崩了|崩了|重启|restart|crash|failover|fallback|selectModel|candidate|provider|stack trace|ECONN|ETIMEDOUT|dsh[ -]?(?:down|error)|session\/|turn\/end|Error:|⚠️/i;

/**
 * Group sends (send_group_msg / send_msg with a group_id) whose text carries internal error, restart or model text.
 * Owner private alerts are not group sends and never count. `extra` regexes widen the pattern.
 */
export function groupLeaks(log, { extra = [] } = {}) {
  return log.filter((e) => {
    if (e.side !== 'onebot' || e.kind !== 'action') return false;
    if (!(e.action === 'send_group_msg' || (e.action === 'send_msg' && e.params?.group_id !== undefined) || e.action === 'send_group_forward_msg')) return false;
    const text = messageText(e.params?.message);
    return [INTERNAL_TEXT, ...extra].some((re) => re.test(text));
  });
}
