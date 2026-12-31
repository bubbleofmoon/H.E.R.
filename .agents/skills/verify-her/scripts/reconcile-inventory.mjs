#!/usr/bin/env node
import { readFileSync, readdirSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import path from 'node:path';

const here = path.dirname(fileURLToPath(import.meta.url));
const src = path.resolve(here, '../../../../her/src');
const features = path.resolve(here, '../features');
const rust = file => readFileSync(path.join(src, file), 'utf8').replaceAll('\r', '');
const matches = (s, re) => Array.from(s.matchAll(re), m => m[1]);
function section(source, start, end) {
  const a = source.indexOf(start);
  const b = source.indexOf(end, a + start.length);
  if (a < 0 || b < 0) throw Error('Check Rust inventory parser at ' + start);
  return source.slice(a, b);
}

export function inventory() {
  const front = rust('console_front.rs');
  const consoleSource = rust('console.rs');
  const schedule = rust('console_schedule.rs');
  const routes = new Set();
  const dynamic = new Set();
  const refusals = new Set();
  function tuples(code) {
    for (const [, method, paths] of code.matchAll(/\(\s*"([A-Z]+)",\s*("\/api\/[^"]+"(?:\s*\|\s*"\/api\/[^"]+")*)/g)) {
      for (const url of matches(paths, /"([^"]+)"/g)) routes.add(method + ' ' + url);
    }
  }
  tuples(section(front, 'const EXACT_ROUTES', '];'));
  const dispatch = section(consoleSource, 'fn route_with_caller(', 'fn handle_conn(');
  tuples(dispatch);
  for (const [, method, url] of dispatch.matchAll(/req\.method == "([A-Z]+)"\s*&&\s*req\.path == "(\/api\/[^"]+)"/g)) {
    routes.add(method + ' ' + url);
  }
  for (const file of readdirSync(src).filter(f => /^console_\w+\.rs$/.test(f))) {
    const code = rust(file);
    if (code.includes('fn is_route_for(') || code.includes('fn is_route(')) {
      tuples(code.split(/\n#\[cfg\(test\)\]\nmod \w+/)[0]);
    }
  }
  const inspector = rust('console/inspector.rs');
  if (!inspector.includes('req.method != "GET"')) throw Error('Check inspector methods');
  for (const url of matches(inspector, /const \w+: &str = "(\/api\/[^"]+)"/g)) routes.add('GET ' + url);
  const memory = section(front, 'path.strip_prefix("/api/memory/")', 'let body_limit');
  for (const name of matches(memory, /"([a-z-]+)"/g)) {
    for (const m of ['GET', 'POST']) routes.add(m + ' /api/memory/' + name);
  }
  for (const [, url, arms] of schedule.matchAll(/path == "(\/api\/schedule[^"]*)" \{\s*match method \{([\s\S]*?)_ =>/g)) {
    for (const method of matches(arms, /"([A-Z]+)" =>/g)) routes.add(method + ' ' + url);
  }
  const runs = section(schedule, 'path.strip_prefix("/api/schedule/runs/")', 'rsplit_once');
  const run = runs.match(/method != "(\w+)"/)[1] + ' /api/schedule/runs/<runId>';
  dynamic.add(run);
  dynamic.add(run + runs.match(/strip_suffix\("([^"]+)"\)/)[1]);
  const action = schedule.match(/"(\w+)" => act\(caller/)[1] + ' /api/schedule/';
  for (const kind of ['item', 'approval', 'system']) {
    const body = section(schedule, 'fn ' + kind + '_action(', '\n}');
    if (kind === 'system') {
      for (const [, names, result] of body.matchAll(/((?:"\w+"\s*\|\s*)*"\w+")\s*=>\s*(\{\s*\}|return\s+Err\s*\(\s*\(\s*409\s*,)/g)) {
        for (const op of matches(names, /"(\w+)"/g)) {
          (result.startsWith('return') ? refusals : dynamic).add(action + 'system:<task>/' + op);
        }
      }
      continue;
    }
    const names = section(body, 'matches!(action,', ')');
    for (const op of matches(names, /"(\w+)"/g)) {
      dynamic.add(action + kind + ':<id>/' + op);
    }
  }
  const timers = section(schedule, 'match (kind, action)', '\n}');
  for (const [, tuples, refusal] of timers.matchAll(/((?:\(\s*"\w+"\s*,\s*"\w+"\s*\)\s*\|?\s*)+)=>\s*(\{\s*Err\s*\(\s*\(\s*409\s*,)?/g)) {
    for (const [, kind, op] of tuples.matchAll(/\(\s*"(\w+)"\s*,\s*"(\w+)"\s*\)/g)) {
      (refusal ? refusals : dynamic).add(action + kind + ':<key>/' + op);
    }
  }
  const slang = section(front, 'path.strip_prefix("/api/slang/")', '_ => false');
  for (const [, methods, suffix] of slang.matchAll(/\(([^,]+), \[id(?:, ([^\]]+))?\]\)/g)) {
    for (const method of matches(methods, /"([A-Z]+)"/g)) {
      for (const op of suffix ? matches(suffix, /"(\w+)"/g) : ['']) {
        dynamic.add(method + ' /api/slang/<id>' + (op ? '/' + op : ''));
      }
    }
  }
  const entry = rust('entry.rs');
  const commands = matches(entry, /args\s*\.\s*get\s*\(\s*1\s*\)\s*\.\s*map\s*\(\s*String\s*::\s*as_str\s*\)\s*==\s*Some\s*\(\s*"([^"]+)"\s*\)/g);
  const options = entry.match(/match\s+args\s*\[\s*index\s*\]\s*\.\s*as_str\s*\(\s*\)\s*\{([\s\S]*?)arg\s+if\s+arg\s*\.\s*starts_with/);
  if (!options) throw Error('Check Rust CLI flag parser');
  const flags = matches(options[1], /"(--[\w-]+)"/g);
  flags.push(...matches(rust('install_root.rs'), /args\s*\[\s*index\s*\]\s*==\s*"(--[\w-]+)"/g));
  if (!commands.length || !flags.length) throw Error('Empty Rust CLI command or flag inventory');
  const cli = new Set([...commands, ...flags]);
  const taskSource = rust('tasks.rs');
  const ids = new Map(Array.from(taskSource.matchAll(/TaskId::(\w+) => "([^"]+)"/g), m => [m[1], m[2]]));
  const tasks = matches(section(taskSource, 'const REGISTRY:', '\n];'), /id:\s*TaskId::(\w+)/g)
    .map(id => ids.get(id) ?? 'unknown task ' + id);
  const settingsDomains = readdirSync(path.join(src, 'settings/registry')).filter(f => f.endsWith('.rs'));
  return { routes: [...routes].sort(), dynamic: [...dynamic].sort(), refusals: [...refusals].sort(), cli: [...cli], tasks, settingsDomains };
}

export function reconcile() {
  const index = readFileSync(path.join(features, 'README.md'), 'utf8');
  const unmapped = [];
  const docs = readdirSync(features).filter(f => f.endsWith('.md') && f !== 'README.md').map(file => {
    if (!index.includes('](./' + file + ')')) unmapped.push('index ' + file);
    return readFileSync(path.join(features, file), 'utf8');
  }).join('\n');
  const literals = new Set(matches(docs, /`([^`\n]+)`/g));
  const counts = {};
  for (const [family, items] of Object.entries(inventory())) {
    counts[family] = items.length;
    if (family === 'routes') {
      counts.get = items.filter(item => item.startsWith('GET ')).length;
      counts.post = items.filter(item => item.startsWith('POST ')).length;
    }
    if (family === 'cli') {
      counts.flags = items.filter(item => item.startsWith('--')).length;
      counts.commands = items.length - counts.flags;
    }
    if (family === 'refusals' && items.length !== 8) unmapped.push('expected eight schedule refusals');
    if (!items.length) unmapped.push('empty parser result for ' + family);
    for (const item of items) {
      const label = ({ cli: 'her-cli ', tasks: 'task ', settingsDomains: 'settings/registry/' }[family] ?? '') + item;
      if (!literals.has(label)) unmapped.push(label);
    }
  }
  console.log(JSON.stringify({ ...counts, unmapped }, null, 2));
  if (unmapped.length) process.exitCode = 1;
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) reconcile();
