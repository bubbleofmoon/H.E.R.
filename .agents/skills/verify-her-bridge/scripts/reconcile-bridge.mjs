import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const here = path.dirname(fileURLToPath(import.meta.url));
const source = file => fs.readFileSync(path.resolve(here, '../../../../her', file), 'utf8');
const names = tools => tools.map(tool => tool.name);

export function inventory() {
  const qq = names(JSON.parse(source('spec/tools-snowluma-safe.json')).tools);
  const block = source('src/mcp.rs').match(/^fn memory_tools\(\)[^]*?^}/m)?.[0] ?? '';
  const memory = [...block.matchAll(/"name"\s*:\s*"(\w+)"/g)].map(m => m[1]);
  const aux = JSON.parse(source('spec/aux-baseline.json'));
  const host = names(aux.host[1].result.tools);
  const search = names(aux.search[1].result.tools);
  const dispatch = source('src/aux_mcp.rs');
  for (const [list, count, label] of [[qq, 35, 'QQ'], [memory, 7, 'memory'],
    [host, 1, 'host'], [search, 2, 'search'], [[...host, ...search], 3, 'aux']]) {
    if (!list.length || list.length !== count || !list.every(n => typeof n === 'string' && /^\w+$/.test(n))) {
      throw Error('Unexpected ' + label + ' inventory, expected ' + count);
    }
  }
  const all = [...qq, ...memory, ...host, ...search];
  if (new Set(all).size !== all.length || !qq.every(n => n.startsWith('qq_')) ||
      ![...host, ...search].every(n => dispatch.includes('"' + n + '" =>'))) {
    throw Error('Duplicate tool or source mismatch');
  }
  return { qq, memory, host, search, all };
}

export function reconcile() {
  const { qq, memory, host, search, all } = inventory();
  const dir = path.resolve(here, '../features');
  const guides = fs.readdirSync(dir).filter(n => n.endsWith('.md') && n !== 'README.md');
  const words = new Set(guides.flatMap(n => fs.readFileSync(path.join(dir, n), 'utf8').match(/\w+/g) ?? []));
  const unmapped = all.filter(name => !words.has(name));
  console.log(JSON.stringify({ qq: qq.length, memory: memory.length, auxiliary: host.length + search.length,
    total: all.length, guides: guides.length, unmapped }, null, 2));
  if (unmapped.length) process.exitCode = 1;
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) reconcile();
