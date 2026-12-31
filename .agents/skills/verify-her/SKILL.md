---
name: verify-her
description: Verify HER headless console HTTP and her-cli behavior using isolated Windows or Linux fixtures. Use for access, browser authentication, modes, audited settings, paused turns, backup restore, process isolation, CLI diagnostics, refusals and source inventory reconciliation.
---

# Verify HER

## Launch

Use Node 20 or newer, a same-revision her-cli and two fresh, disjoint directories in authorized ticket storage outside the checkout. Use the parity-clock build for the full restore drive. For SQLite readback use a Node version exposing `node:sqlite` or Python 3 with sqlite3.

```sh
node .agents/skills/verify-her/scripts/verify-her.mjs launch --cli "$CLI" --run-dir "$RUN" --evidence-dir "$EVIDENCE" --state "$RUN/state.json"
```

Run from the source checkout or supply `--commit` with the built revision. The helper records the executable digest and uses the selected binary's development-root guard. It checks the default install root and any inherited `HER_INSTALL_ROOT` separately. It rejects protected, redirected and overlapping paths, including evidence under an owned run. State defaults to `state.json` directly under the run directory.

The runtime and install root are siblings inside the run directory. Child environments use an OS allowlist, a `PATH` limited to validated tool directories, disposable home and temp paths, a run ID, a pinned install root and `HER_TEST_BLOCK_PUBLIC_HOSTS=1`. Dependencies use loopback port 1 for refusal only. The helper reserves and releases a nonzero loopback port, launches the hidden console and retries a lost reservation.

## Doctor

```sh
node .agents/skills/verify-her/scripts/verify-her.mjs doctor --state "$RUN/state.json"
```

Require exit zero. Check the manifest, marker, executable hash, process creation stamp, health PID and port, authenticated status, migrated settings, owner, dependencies and fixture run ID. Inspect `doctor.json` on failure. Never point this helper at an existing installation.

## Drive

Choose a scripted row in the [feature index](./features/README.md). Run sequentially. Each drive checks readiness before and after. Authentication, recovery, backup and isolation use additional owned consoles with separate cleanup receipts.

```sh
node .agents/skills/verify-her/scripts/verify-her.mjs drive --state "$RUN/state.json" --feature console-status-and-mode
```

For manual recipes, use the same selected runtime and sanitized child environment. The following example in a Node ESM session from the repository root shows the client convention. Inspect selected non-sensitive fields only.

```js
const { loadState, doctor, api, cli } = await import('./.agents/skills/verify-her/scripts/runtime.mjs')
const s = loadState(process.env.RUN + '/state.json')
await doctor(s)
console.log((await api(s, '/api/status')).mode)
console.log(JSON.parse(cli(s, ['tasks', 'list', '--runtime-root', s.runtimeRoot])).tasks.map(t => t.id))
```

Pass a JSON body as the third argument for POST. For slang edits or deletion set `method` in the fourth argument to PATCH or DELETE. Machine calls use `x-console-token`. Browser writes require the canonical origin and JSON. Never supply the same root selector in both environment and arguments. For manual service starts include `--runtime-root R --console-port P` and exactly one startup mode.

## Evidence

Keep `manifest.json`, `doctor.json` and `cleanup.json` in the evidence directory. Each scripted feature writes `proof.json`, `actions.jsonl`, `before.json`, `after.json` and `side-effects.json` in its own subdirectory. Repeating a drive replaces that feature's latest proof. Use a fresh run for independent retention.

Review commit, executable SHA-256, platform, profile, action, expectation, observation, independent effects and stand-in limits. Only `pass` establishes the stated checks. Record failed assertions as `fail`, missing prerequisites as `blocked` and untouched manual cases as `not-run`. Keep raw credentials, cookies, archives, database copies and process output out of evidence. Treat the disposable state file as private.

## Cleanup

```sh
node .agents/skills/verify-her/scripts/verify-her.mjs cleanup --state "$RUN/state.json"
```

Always clean up after a drive failure. The helper compares ownership records and matches PID with creation time before termination. It checks port release, removes only the owned run tree and verifies retained evidence. Cleanup refuses foreign ownership markers and nested `proof.json` files. If a drive was interrupted with a peer still present, verify its ownership and clean it up first using its own `peer/state.json`. Investigate mismatches without terminating unrelated processes or deleting evidence.

## Helpers

- [verify-her.mjs](./scripts/verify-her.mjs) dispatches launch, doctor, drive, reconcile and cleanup.
- [runtime.mjs](./scripts/runtime.mjs) owns fixture creation, process identity, HTTP and CLI access and teardown.
- [reconcile-inventory.mjs](./scripts/reconcile-inventory.mjs) compares Rust dispatch, policy, tasks and registry files with the feature guides. Run `node .agents/skills/verify-her/scripts/reconcile-inventory.mjs` or use the helper's `reconcile` command. Resolve every unmapped literal before accepting the index.

## Stand-in Gaps

Static coverage does not prove execution. The loopback fixture does not establish general network confinement, live QQ, DSH, model or voice delivery, desktop sign-in, native scheduling, elevated ACLs or installed update behavior. Use offline companion fixtures for these checks. The recovery drive verifies ledger decisions only. The confirmed restore CLI alone receives fixed `HER_TEST_RESTORE_CONTROL=stdio` and `HER_TEST_RESTORE_HEALTH=pass`. The drive uses real archive and file transactions with parity process and health controls, followed by a separately owned console restart. Normal supervisor convergence and rollback require their own proof.
