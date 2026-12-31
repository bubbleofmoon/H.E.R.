import fs from 'node:fs';
import path from 'node:path';
import assert from 'node:assert/strict';
import { fileURLToPath } from 'node:url';

const features = fileURLToPath(new URL('../features/', import.meta.url));
const catalogue = new URL('../../../../her/tests/ui/catalogue.json', import.meta.url);

// JSON.parse silently overwrites duplicate keys. Inspect the original member names too.
function functionKeys(raw) {
  let depth = 0;
  let inFunctions = false;
  const ids = [];
  for (const [token] of raw.matchAll(/"(?:\\.|[^"\\])*"\s*:|"(?:\\.|[^"\\])*"|[{}\[\]]/g)) {
    if (token.endsWith(':')) {
      const name = JSON.parse(token.slice(0, -1));
      if (depth === 1) inFunctions = name === 'functions';
      else if (depth === 2 && inFunctions) ids.push(name);
    } else if ('{['.includes(token)) depth++;
    else if ('}]'.includes(token)) depth--;
  }
  return ids;
}

const expectedNonPositive = new Map([
  ['backup-restore', 'unavailable'],
  ['lifecycle', 'unavailable'],
  ['memory-forget', 'refusal'],
  ['memory-index', 'refusal'],
  ['memory-preview', 'refusal'],
  ['memory-search', 'refusal'],
  ['memory-write', 'refusal'],
  ['release-approve', 'refusal'],
  ['restart', 'unavailable'],
  ['slang-batch-research', 'refusal'],
  ['slang-extract', 'refusal'],
  ['stickers-collect', 'unavailable'],
  ['stickers-preview', 'unavailable'],
  ['stickers-send', 'unavailable'],
  ['test-send', 'unavailable'],
  ['voice-send', 'unavailable'],
  ['workspace-reset', 'unavailable'],
]);

export function reconcile() {
  const raw = fs.readFileSync(catalogue, 'utf8');
  const { inventory, functions } = JSON.parse(raw);
  const ids = Object.keys(functions);
  assert(ids.length > 0, 'Empty UI catalogue');
  assert.deepEqual(functionKeys(raw), ids, 'Duplicate or malformed function IDs');
  for (const id of expectedNonPositive.keys()) assert(Object.hasOwn(functions, id), 'Unknown expected classification ID: ' + id);
  const areas = {};
  for (const { area, label, sources, section } of Object.values(functions)) {
    assert(area && label && section && sources.length, 'Incomplete definition');
    areas[area] = (areas[area] ?? 0) + 1;
  }
  assert.deepEqual(areas, inventory, 'Area totals disagree with inventory');

  const guides = fs.readdirSync(features).filter(name => name.endsWith('.md') && name !== 'README.md');
  const mapped = new Set();
  const counts = { positive: 0, refusal: 0, unavailable: 0 };
  for (const guide of guides) {
    const body = fs.readFileSync(path.join(features, guide), 'utf8');
    for (const line of body.split('\n').filter(line => line.startsWith('| `'))) {
      const [, id, kind, source] = /^\| `([^\x60]+)` \| (positive|refusal|unavailable) \| `([^\x60]+)` \|/.exec(line) ?? [];
      assert(id && Object.hasOwn(functions, id), 'Unknown or malformed mapping in ' + guide);
      assert(!mapped.has(id), 'Duplicate guide mapping for ' + id);
      assert.equal(kind, expectedNonPositive.get(id) ?? 'positive', 'Wrong classification for ' + id);
      const def = functions[id];
      assert.equal(guide, (def.area === 'auth' ? 'authentication' : def.area) + '.md', 'Wrong guide for ' + id);
      assert.equal(source, def.sources.join(', '), 'Stale walk source for ' + id);
      mapped.add(id);
      counts[kind]++;
    }
  }
  return { total: ids.length, areas, guides: guides.length, ...counts, unmapped: ids.filter(id => !mapped.has(id)) };
}

export function report() {
  const result = reconcile();
  console.log(JSON.stringify(result));
  if (result.unmapped.length) process.exitCode = 1;
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) report();
