---
name: verify-her-control-stop
description: "Verify the dev-only HER control_stop example with disposable offline trials, evidence reconciliation and explicitly gated Windows fixtures. Use for known-control and Stop pilot evidence only. No production or general desktop authority."
---

# Verify the HER control and Stop pilot

## Launch

Use Node 20+ on Windows or Linux. Select a trusted, same-revision `control_stop` example built through the repository validation slot. Set `$bin` to its absolute path and `$ticketDir` to authorized private ticket storage. In PowerShell from the checkout root run the following.

```powershell
$helper = '.agents/skills/verify-her-control-stop/scripts/verify-her-control-stop.mjs'
$base = Join-Path $ticketDir ([guid]::NewGuid().ToString('N'))
$run = Join-Path $base 'run'
$evidence = Join-Path $base 'evidence'
$state = Join-Path $run 'state.json'
node $helper launch --bin $bin --run-dir $run --evidence-dir $evidence
```

Both directories must be absent, local, disjoint and outside the checkout, other verification runs, evidence and protected roots. Use a fixed drive on Windows. Avoid redirects, UNC, short names and parent traversal. The helper checks inherited runtime selectors before isolating children. Optional `--state` selects a direct JSON child of the run directory. Reserve `manifest.json` and `proof.json`. Supply `--commit <sha>` when checkout HEAD does not identify the build. A recorded hash identifies the selected executable. Verify build provenance separately.

Launch checks inherited `HER_INSTALL_ROOT` (rejecting relative paths before creating directories) and accepts optional `--cli <her-cli>` to run `install-root check-development` against both roots using default and inherited install selections. It creates private state, `.verify-her-control-stop-owned.json` and an evidence manifest. No process or listener stays open. Never supply production roots, a service executable or a desktop target.

## Doctor

```powershell
node $helper doctor --state $state
node $helper doctor --state $state --feature native-smoke
```

The first command checks ownership, platform, executable SHA-256, run contents, write access and pending launch state. The optional feature check blocks Windows-only modes on Linux. A Windows platform check cannot establish desktop availability, consent or window identity. The pilot checks its own fixture during collection. Review `doctor.json` and require exit 0 for the intended mode. Integrity failures exit 1. Missing platform capability exits 2.

## Drive

Follow the [six feature guides](features/README.md). Run sequentially and check each exit before proceeding.

```powershell
node $helper drive --state $state --feature offline-control
node $helper drive --state $state --feature evidence-reconciliation
```

Use `--allow-native` only for an authorized Windows hidden fixture. Use `--allow-interactive` only when the owner explicitly requests that particular visible pilot trial and is present to select the new fixture. The owner operates the fixture. Never select, capture, control or close another window. See the interactive guides before any opt-in.

Each collection gets a new private output directory. The helper waits for exit and runs a new process to reconcile successful collections. The reconciliation feature also challenges missing and partial output. Only `pass` exits 0. Assertion failures exit 1. Both `blocked` and `not-run` exit 2.

## Evidence

Keep the evidence directory private. It contains `manifest.json`, `doctor.json`, per-feature `proof.json` and `side-effects.json`, then `cleanup.json`. Each drive first replaces its proof with an interrupted failure. Read only the final proof and matching effects. Repeating a feature replaces its latest result. Use a fresh launch to retain separate trials.

The proof records run, revision, executable digest, profile, commands, exits, limits and checked group measurements. Side effects record file hashes, paired rows, target receipts, visible effects, Stop sources and relevant refusal checks. Inspect raw pilot files under `$run/outputs/<outputId>` privately before cleanup. Keep row payloads, desktop details and process streams out of retained summaries. A setup refusal can leave `incomplete.json` instead of logs. Never count that as a completed trial.

## Cleanup

```powershell
node $helper cleanup --state $state
```

Clean up after success, failure or skips. Require a passing receipt, absent run tree and identical retained proof hashes. Cleanup checks the exact top-level marker, state and manifest. It refuses pending launches, nested proofs, other ownership markers and unsafe paths. Only the run tree is removed. Raw measurements there are disposable.

The helper journals each launch before spawning and clears it after confirmed spawn failure or observed child exit. An interrupted command can leave `.control-stop-active` or `pendingLaunch`. Preserve both trees for investigation. Never bypass the lock, clear the journal by hand or terminate by name or PID alone. The helper never adopts or kills a process.

## Helpers

[verify-her-control-stop.mjs](scripts/verify-her-control-stop.mjs) uses Node built-ins. On Linux use the same arguments with absolute local paths. Children use the validated executable directory as PATH, disposable home, temp and install roots, a run identifier and `HER_TEST_BLOCK_PUBLIC_HOSTS=1`. No inherited proxies, provider settings or runtime selectors reach the pilot. No fake services are needed.

Check [the pilot contract](../../../her/examples/control_stop/README.md) and [evidence implementation](../../../her/examples/control_stop/evidence.rs) when the example changes.

## Stand-in Gaps

The logical fixture and hidden Win32 smoke use synthetic grants and a fake planner. Scripted interruption does not establish physical owner input. Interactive measurements still require owner review and independent checks of display, load, isolation and unavailable external connectivity. No mode verifies live inference, unrestricted desktop control, unrelated applications, input injection, device capture, real messaging or installed HER behavior. Dialogue and visual tests have separate component boundaries.
