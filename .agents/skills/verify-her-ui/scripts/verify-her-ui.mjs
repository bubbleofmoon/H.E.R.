import { report } from './reconcile-ui.mjs';
import { cleanup, doctor, launch, loadState } from './runtime.mjs';
import { blocked, check, reason } from './safety.mjs';
import { drive } from './drives.mjs';

async function main([command, ...args]) {
  const options = new Map([
    ['launch', ['cli', 'run-dir', 'evidence-dir', 'state', 'browser', 'commit']],
    ['doctor', ['state']], ['drive', ['state', 'feature']], ['cleanup', ['state']], ['reconcile', []],
  ]);
  check(options.has(command), 'Choose launch, doctor, drive, cleanup or reconcile');
  const opts = {};
  for (let i = 0; i < args.length; i += 2) {
    const key = args[i].slice(2);
    const value = args[i + 1];
    check(args[i].startsWith('--') && options.get(command).includes(key) &&
      !Object.hasOwn(opts, key) && value && !value.startsWith('--'), 'Invalid or duplicate argument');
    opts[key] = value;
  }
  if (command === 'reconcile') return report();
  if (opts.browser === 'webview2') {
    blocked('Windows WebView2 is delegated. See features/webview2-desktop-shell.md and run node her/tests/ui/run.mjs');
  }
  if (command === 'launch') return launch(opts);
  const s = loadState(opts.state);
  if (command === 'doctor') return (await doctor(s)).report;
  if (command === 'drive') return drive(s, opts.feature);
  return cleanup(s);
}

try {
  const result = await main(process.argv.slice(2));
  if (result) console.log(JSON.stringify(result));
} catch (e) {
  console.error(JSON.stringify({ status: e.blocked ? 'blocked' : 'fail', reason: reason(e) }));
  process.exitCode = e.blocked ? 2 : 1;
}
