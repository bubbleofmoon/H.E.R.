import { parseArgs } from 'node:util';
import { blocked, check, reason } from './safety.mjs';
import { cleanup, doctor, launch, load } from './runtime.mjs';
import { drive } from './drives.mjs';
import { reconcile } from './reconcile-bridge.mjs';

try {
  if (Number(process.versions.node.split('.')[0]) < 20) blocked('Use Node 20 or newer');
  const [command, ...args] = process.argv.slice(2);
  const commands = new Map([
    ['launch', ['cli', 'run-dir', 'evidence-dir', 'state', 'commit']],
    ['doctor', ['state']], ['drive', ['state', 'feature']], ['cleanup', ['state']], ['reconcile', []],
  ]);
  check(commands.has(command), 'Use launch, doctor, drive, reconcile or cleanup');
  const options = Object.fromEntries(commands.get(command).map(name => [name, { type: 'string', multiple: true }]));
  const { values } = parseArgs({ args, options });
  const opts = {};
  for (const [name, items] of Object.entries(values)) {
    check(items.length === 1 && items[0].trim(), 'Use each selector exactly once');
    opts[name] = items[0];
  }
  if (command === 'reconcile') reconcile();
  else if (command === 'launch') {
    const s = await launch(opts);
    console.log(JSON.stringify({ runId: s.runId, state: s.statePath, status: 'ready' }));
  } else {
    const s = load(opts.state, command === 'doctor');
    const result = command === 'doctor' ? await doctor(s)
      : command === 'cleanup' ? await cleanup(s) : await drive(s, opts.feature);
    console.log(JSON.stringify({ runId: s.runId, status: result.status ?? 'pass', reason: result.reason }));
  }
} catch (e) {
  console.error(JSON.stringify({ status: e.blocked ? 'blocked' : 'fail', reason: reason(e) }));
  process.exitCode = e.blocked ? 2 : 1;
}
