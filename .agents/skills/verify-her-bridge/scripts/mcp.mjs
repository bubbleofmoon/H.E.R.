import { createInterface } from 'node:readline';
import { isDeepStrictEqual as equal } from 'node:util';
import { alive, check, identity, start, stop } from './safety.mjs';
import { args, save, session } from './runtime.mjs';
import { inventory } from './reconcile-bridge.mjs';

const services = {
  qq: ['--mcp-serve', 'snowluma-safe'],
  host: ['--mcp-host-serve', 'snowluma-host'],
  search: ['--mcp-web-search-serve', 'web-search-safe'],
};
function expected(s, service, key, spec) {
  if (service !== 'qq') return spec[service];
  if (!s.keys.includes(key)) return [];
  const owner = key === s.keys[1];
  const memory = owner ? spec.memory : ['memory_write', 'memory_search', 'memory_forget', 'history_lookup'];
  // profile.rs, social_state::reserved2_menu_tool_for_runtime and qq_tools::registered.
  const excluded = new Set(['qq_list_groups', 'qq_get_group_members', 'qq_get_group_history',
    ...(owner ? ['qq_send_group_message', 'qq_reply', 'qq_send_burst'] : ['qq_send_private_message'])]);
  const qq = s.mode === 'chatonly' ? spec.qq.filter(n => n === 'qq_status')
    : spec.qq.filter(n => !excluded.has(n) && !/sticker|voice/.test(n));
  check(qq.length === (s.mode === 'chatonly' ? 1 : owner ? 20 : 22), 'Unexpected source profile');
  return [...qq, ...memory];
}
async function timed(promise, ms, onTimeout) {
  let timer;
  try {
    return await Promise.race([promise, new Promise(resolve => {
      timer = setTimeout(() => resolve(onTimeout), ms);
    })]);
  } finally { clearTimeout(timer); }
}

export async function mcp(s, proof, service, key, work = async () => {}) {
  check(!s.processes.mcp, 'MCP child already recorded');
  const [flag, name] = services[service];
  const spec = inventory();
  const wanted = expected(s, service, key, spec);
  const token = key && s.keys.includes(key) ? session(s, key) : '';
  const binding = key ? { QQ_SESSION_KEY: key, QQ_SESSION_TOKEN: token } : {};
  const { child, proc } = await start(s, 'mcp', args(s, flag), binding);
  const receipt = { ...proc, runId: s.runId, flag, eof: false, calls: [] };
  proof.observed.children.push(receipt);
  s.processes.mcp = proc;
  const closed = new Promise(resolve => child.once('close', (code, signal) => resolve({ code, signal })));
  let ioFailed = false;
  child.stdin.on('error', () => { ioFailed = true; });
  const lines = createInterface({ input: child.stdout, crlfDelay: Infinity });
  const iterator = lines[Symbol.asyncIterator]();
  let counter = 0;
  function send(method, params, id) {
    child.stdin.write(JSON.stringify({ jsonrpc: '2.0', method, params, id }) + '\n');
  }
  async function rpc(method, params = {}) {
    const id = ++counter;
    send(method, params, id);
    const line = await timed(iterator.next(), 20000, null);
    check(line && !line.done && !ioFailed, 'MCP missing response to ' + method);
    const r = JSON.parse(line.value);
    check(r.jsonrpc === '2.0' && r.id === id && r.result && !r.error, 'Invalid MCP envelope for ' + method);
    return r.result;
  }
  async function call(tool, fields = {}, refusal = false) {
    check(spec.all.includes(tool), 'Unknown fixture tool');
    const params = /^(memory_|settings_|history_)/.test(tool) ? { key, token, ...fields } : fields;
    const result = await rpc('tools/call', { name: tool, arguments: params });
    check(result.content?.length === 1 && result.content[0].type === 'text' &&
      typeof result.content[0].text === 'string' && result.content[0].text.length > 0 &&
      (refusal ? result.isError === true : !result.isError), 'Unexpected MCP outcome for ' + tool);
    receipt.calls.push({ tool, refusal });
    return result.content[0].text;
  }
  try {
    save(s);
    const protocolVersion = '2025-03-26';
    const init = await rpc('initialize', { protocolVersion, capabilities: {},
      clientInfo: { name: 'bridge-fixture', version: '1' } });
    check(init.protocolVersion === protocolVersion && init.serverInfo?.name === name &&
      init.capabilities?.tools?.listChanged === true, 'MCP negotiation failed');
    send('notifications/initialized', {});
    check(equal(await rpc('ping'), {}), 'MCP ping failed');
    const list = (await rpc('tools/list')).tools;
    check(Array.isArray(list) && list.length === wanted.length &&
      equal(list.map(t => t.name).sort(), wanted.sort()), 'Incorrect tool menu for ' + name);
    receipt.tools = wanted;
    receipt.protocolVersion = protocolVersion;
    return await work(call, wanted);
  } finally {
    child.stdin.end();
    const end = await timed(closed, 5000, null);
    if (!end) {
      alive(proc);
      await stop(proc);
      check(await timed(closed, 5000, null), 'MCP child not reaped');
    }
    lines.close();
    check(!identity(proc.pid), 'MCP PID still present');
    delete s.processes.mcp;
    save(s);
    check(end?.code === 0 && !end.signal && !ioFailed, 'MCP unclean EOF');
    receipt.eof = true;
  }
}
