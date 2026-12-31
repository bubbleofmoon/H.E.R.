# Windows and release verification index

Run `node $helper drive --state $state --feature SLUG` using [Launch](../SKILL.md#launch). Each row links the user journey to its evidence boundary.

| Guide and slug | Automated scope | Separate fixture or manual observations |
| --- | --- | --- |
| [Desktop](desktop-startup-and-guards.md) · `desktop-startup-and-guards` | App help, development root, protected runtime, Windows Run JSON | Installed discovery, WebView2 and missing twin, sign-in, navigation, tray health, restart and reconnect, login episodes, updates, tray close/quit and `physical-tray-smoke` |
| [Supervisor](supervisor-desired-state.md) · `supervisor-desired-state` | Status, revision conflict, confirmation, broken config, stop, audit, external supervisor refusal | Owners, residents, watchdog and stop races, task revocation, legacy launchers, restart authority, health, relay, voice, dependency and login recovery |
| [Scheduler](scheduler-file-fixture.md) · `scheduler-file-fixture` | Install, read, compare, drift and remove | Native logon, installer identity and highest run level |
| [Updater](updater-handover-and-rollback.md) · `updater-handover-and-rollback` | Syntax, fixed image, prune and recovery refusals | Retirement, trial, rollback, startup fallback, interrupted links, pruning and restore exclusion |
| [Signed releases and dependencies](signed-release-and-deps.md) · `signed-release-install` | Recipe only | Discovery, trust rotation, install, approvals, idle gate, offline SnowLuma upgrades and rollback |
| [Maintenance](release-and-move-rehearsal.md) · `release-and-move-rehearsal` | Isolated script parser and Inventory guard refusals | Lifecycle chains, window observer, synthetic move, abort, rollback, archive, quarantine and cleanup recovery |
| [Elevated ACLs](elevated-acl-and-native-gaps.md) · `elevated-acl-785` | Recipe only | #785, elevated owner, protected files, installer SID, inaccessible process and native scheduler |

The [offline scripts handoff](../../verify-her-offline-scripts/features/README.md#desktop-handoff-under-lifecycle) inventories `scripts/lifecycle/` including fixture path and process helpers, adapters, fakes, release runners, encoding and pinning regressions. Also check `scripts/fixture-paths.mjs` and `scripts/ci/run-script-tests.py` when changing fixture orchestration. Packaging and publication mocks stay with that skill. Keep offline tools, native Windows, installed test releases and interrupted or multi-instance profiles separate. Correlate evidence by run ID and candidate hash without sharing roots.
