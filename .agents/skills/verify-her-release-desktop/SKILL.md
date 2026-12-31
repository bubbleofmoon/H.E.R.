---
name: verify-her-release-desktop
description: Verify HER Windows desktop startup, supervisor desired state, file-backed scheduler, fixed updater refusals and maintenance rehearsal guards. Use for isolated CLI proofs and routing signed test releases, dependency upgrades, elevated ACL and native tray checks.
---

# Verify HER release and desktop

## Launch

Use Node 20+ and trusted, same-revision binaries from an offline build slot. In PowerShell from the checkout, set `$ticketDir` to approved private orchestration storage and `$bin` to the build folder. Keep paths short. Use fresh empty, disjoint local directories outside checkouts, installations and other runs.

```powershell
$helper = '.agents/skills/verify-her-release-desktop/scripts/verify-her-release-desktop.mjs'
$base = Join-Path $ticketDir ([guid]::NewGuid().ToString('N'))
$run = Join-Path $base 'run'
$evidence = Join-Path $base 'evidence'
$state = Join-Path $run 'state.json'
node $helper launch --cli "$bin/her-cli.exe" --her "$bin/her.exe" --updater "$bin/herupdate.exe" --run-dir $run --evidence-dir $evidence --state $state
```

Omit `--her` or `--updater` for CLI-only runs. Their respective drives then report `blocked`. Supply `--commit SHA` to override Git HEAD when identifying the build. State defaults to `state.json` directly under scratch. Reserve `manifest.json` and `proof.json`.

Launch checks both directories with `install-root check-development --runtime-root PATH` against the default boundary and any caller-selected install root. The run owns sibling `install`, `runtime`, `home` and `temp` directories and the initially absent `scheduler.xml`. The stopped fixture uses generated console authentication, disabled release policy and loopback dependency URLs. Never import account settings, run a real service or select a shared install.

## Doctor

```powershell
node $helper doctor --state $state
```

Require exit 0. Verify the run marker and manifest, selected binary SHA-256 values, root layout, fixture files, stopped desired record and absent task through CLI readback. The child environment uses only validated tool directories on PATH, disposable home and temp settings, pinned `HER_INSTALL_ROOT` and `HER_TASK_SCHEDULER_FILE`, and `HER_TEST_BLOCK_PUBLIC_HOSTS=1`. It drops inherited selectors, proxies and provider credentials. Use an offline host for independent network confinement.

## Drive

Run sequentially after doctor. Stop on the first unexpected exit and preserve evidence. The [index](features/README.md) distinguishes each automated assertion from separate native work.

```powershell
foreach ($feature in 'scheduler-file-fixture','supervisor-desired-state','updater-handover-and-rollback','desktop-startup-and-guards','release-and-move-rehearsal') {
  node $helper drive --state $state --feature $feature
  if ($LASTEXITCODE -ne 0) { throw "Check $feature proof" }
}
```

Use Windows PowerShell 5.1 for the maintenance drive. Windows adds file-backed Run registration to the desktop checks. The slugs `signed-release-install`, `physical-tray-smoke` and `elevated-acl-785` return `not-run` with the recipe and guide. Use separate fresh fixtures and authorization for those checks.

## Evidence

Keep `manifest.json`, `doctor.json` and `cleanup.json` outside scratch. Each feature directory holds `proof.json`, `actions.jsonl`, `before.json`, `after.json` and `side-effects.json`. A drive replaces the previous result with an atomic failure before inspection. Use a new run to retain earlier attempts. Review commit, binary hashes, run ID, expected exits, actual observations, disk effects and gaps. Exit 0 means `pass`, 1 means `fail`, and 2 means `blocked` or `not-run`. A rejected unsafe path can prevent a receipt. Keep private state, raw child streams, XML principals and signing material out of evidence.

## Cleanup

```powershell
node $helper cleanup --state $state
```

Run after success or failure. Require the exact top-level marker, matching run ID and state hash, no unresolved `pendingLaunch` and no foreign markers, links or proofs in scratch. The helper waits for synchronous commands and has no resident to terminate. It removes only the run directory and compares every retained proof digest and the manifest. On an interrupted command preserve the run and investigate the active lock and process identity. Never clear a lock blindly or stop by name. Require recorded PID, creation time and image match before stopping any separately owned native fixture process.

## Helpers

[Dispatcher](scripts/verify-her-release-desktop.mjs) serializes commands. [Safety](scripts/safety.mjs) checks protected paths, ancestor records and plain files. [Runtime](scripts/runtime.mjs) manages isolated commands and receipts. [Drives](scripts/drives.mjs) checks observable effects. See [Windows lifecycle](../../../docs/agents/windows-lifecycle.md), [native proofs](../../../docs/agents/windows-native-proofs.md), [release pipeline](../../../docs/agents/release-pipeline.md) and [desktop smoke](../../../docs/release-smoke.md).

## Stand-in Gaps

- Non-elevated and file-backed fixtures cannot establish elevated-owner ACL equivalence (#785).
- `HER_TASK_SCHEDULER_FILE` cannot establish OS logon, effective SID or Task Scheduler elevation.
- Headless and hidden WebView2 checks cannot prove physical tray interaction, native toast or balloon display, or visible login-window focus.
- Updater refusals leave promotion and rollback untested. An offline `release-test-keys` feed cannot prove public signing keys or hosted release distribution.
- Synthetic move and cleanup rehearsals cannot prove real production data migration. The automated checks stop before inventory or task access.
