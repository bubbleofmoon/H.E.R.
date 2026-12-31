---
name: verify-her-ui
description: Verify the embedded HER console with isolated Playwright browser drives, map the 154 UI functions to full Chromium walks, and select Windows WebView2 desktop proofs. Use for authentication, console pages, redirects, unavailable actions and UI evidence cleanup.
---

# Verify the HER console

## Launch

Use a same-source development `her-cli` with the built `her-ui/dist` embedded under `HER_REQUIRE_UI_DIST=1` and `release-test-keys`. Follow [local validation](../../../docs/agents/rust-validation.md) for the build slot and harness dependencies. Use Node with the repository's Playwright version installed in `her/tests/ui`. Stay offline in a hidden builder session. Use trusted, fresh, disjoint directories in authorized ticket storage outside the checkout. Run from the repository root.

```powershell
$ui = '.agents/skills/verify-her-ui/scripts/verify-her-ui.mjs'
$state = Join-Path $run 'state.json'
node $ui launch --cli $env:HER_TEST_CLI --commit $env:HER_UI_COMMIT --run-dir $run --evidence-dir $evidence --state $state --browser auto
```

Set `$run` and `$evidence` first. State defaults to the path shown. Omit `--commit` only when validated Git can resolve HEAD. Both `auto` and `chromium` prefer bundled Chromium, then system Chrome and Edge. Use `chrome` or `edge` to pin a system browser. Windows discovery checks Program Files for Chrome and Program Files (x86) for Edge. For `--browser webview2` use the [Windows delegation](features/webview2-desktop-shell.md).

Launch checks the default and inherited install roots separately. It rejects protected selectors, path redirections, evidence inside owned runs and runs inside evidence. The hidden console gets a pinned disposable install root, explicit runtime and port, synthetic group and owner, isolated home, temp and scheduler file, validated PATH, `HER_TEST_BLOCK_PUBLIC_HOSTS=1` and loopback refusal stubs on port 1. No provider environment or proxies are inherited.

## Doctor

```powershell
node $ui doctor --state $state
```

Require exit 0. Review `doctor.json` for ownership, executable digest, creation time, listener and health identity, embedded HTML, checked settings, machine status, anonymous browser policy, catalogue and browser discovery. A missing browser or Playwright blocks execution with exit 2. A failed assertion returns 1. Actual heading and cookie checks run during the drive.

## Drive

Use the [feature index](features/README.md). Run one drive at a time. Each starts a fresh browser context against the same console. The first sets a disposable password and subsequent contexts sign in. Use separate launches for independent first-run evidence.

```powershell
node $ui drive --state $state --feature overview-and-auth
```

A scripted pass covers only its asserted interactions. Domain-only and extended recipes return `not-run` with exit 2. The existing aggregate suite creates separate fixtures. Its `her/tests/ui/fixture.mjs:414-421` rebuilds the environment without `HER_TEST_BLOCK_PUBLIC_HOSTS`. Use an externally network-isolated builder allowing loopback only for that suite. Setting the parent variable alone is insufficient.

## Evidence

Keep `manifest.json`, `doctor.json` and `cleanup.json` outside the run. Each completed scripted feature has `proof.json`, `actions.jsonl`, `before.json`, `after.json`, `side-effects.json` and `screenshots/`. Check the commit, SHA-256, run ID, browser, expected result, observed DOM, issues and independent reads. Evidence excludes raw responses, secrets and session state. Treat state as private.

An interrupted drive leaves a failing proof. Accept only `pass`. A failed or blocked drive may have partial files. Repeating a feature replaces its latest result. Use fresh evidence for independent retention. Keep aggregate reports separate and inspect them for sensitive values before sharing anything.

## Cleanup

```powershell
node $ui cleanup --state $state
```

Run after failures too when state exists. Ownership disagreement, pending launch, redirected paths, nested proofs or foreign markers stop teardown. Investigate unresolved launches by recorded PID and creation time without signaling unrelated processes. The helper verifies process exit and port release, removes only the owned run tree and checks SHA-256 for every retained proof and PNG. Require a successful receipt.

## Helpers

- [Dispatcher](scripts/verify-her-ui.mjs), [runtime](scripts/runtime.mjs) and [safety checks](scripts/safety.mjs) own launch, readiness and cleanup.
- [Browser drives](scripts/drives.mjs) use the shared issue watchers and scoped HTTP allowances without invoking the suite fixture.
- Run `node .agents/skills/verify-her-ui/scripts/reconcile-ui.mjs` or `node $ui reconcile`. [Reconciliation](scripts/reconcile-ui.mjs) checks catalogue keys, placement, walk sources and classifications, excluding the index. Require 154 functions and zero unmapped IDs. The suite separately validates the source walks.

## Stand-in Gaps

The short drives check a synthetic console with no live gateway, model, speech or release services. They cannot establish delivery, managed lifecycle, installed updates, elevation, native login or network confinement. Use populated, conflicting-session and interrupted fixtures for deeper claims. Correlate independent bridge, restore or desktop evidence by run and event ID. Chromium, WebView2 CDP and the focused desktop protocol each require their own receipts.
