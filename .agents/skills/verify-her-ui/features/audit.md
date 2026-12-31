# Audit and recovery

## Sub-features

| Catalogue ID | Proof type | Chromium walk | Observation to check |
| --- | --- | --- | --- |
| `audit-recent` | positive | `audit.recent` | Refresh and locate the seeded audit history (read-only) |
| `audit-older` | positive | `audit.older` | Load older entries with the continuation |
| `audit-undo` | positive | `audit.undo` | Challenge then confirm Undo and verify restoration |
| `turns-stuck` | positive | `audit.turns-stuck` | Inspect the paused turn (read-only) |
| `turns-resolve` | positive | `audit.turns-resolve` | Resolve the selected paused turn |
| `inbound-gaps` | positive | `audit.inbound-gaps` | Read the seeded inbound gap (read-only) |
| `inbound-retry` | positive | `audit.inbound-retry` | Retry the selected gap |
| `recovery-record` | positive | `audit.recovery-record` | Filter and inspect the recovery record (read-only) |

## How to get to it (user POV)

Open `/audit` (`审计与恢复`). Choose `审计日志`, filter reversible rows and use `检视 / 撤销` to open the audit inspector. In `恢复与中断记录` inspect `全局回合账本`, gaps and component outcomes.

## Driving it with Playwright and WebView2 CDP

Use the [full-suite recipe](README.md) with `HER_UI_BROWSER=chromium`. Match `audit.*` checks in both viewports.

Run populated Chromium. Filter the exact entry ID, inspect the settings diff, challenge Undo, then confirm it and independently read `/api/settings`. In `inspection.mjs` open a retained timeline from the recovery row, check scope, turn ID and focus restoration. Match the later resolution to a terminal ledger record. Neither desktop subset proves this walk.

## Gotchas

An initial 409 on sensitive Undo must leave state unchanged. The confirmed retry must restore the original value. Timeline inspection must not trigger settlement or resend. Check recovery retries against a synthetic outbox separately.
