# Runtime, backups and updates

## Sub-features

| Catalogue ID | Proof type | Chromium walk | Observation to check |
| --- | --- | --- | --- |
| `lifecycle` | unavailable | `system.lifecycle` | Maintenance and stop requests both return 503 |
| `backup-settings` | positive | `system.backup-settings` | Save retention, time and inclusion policy |
| `backup-run` | positive | `system.backup-run` | Start an isolated backup and correlate its receipt |
| `backup-list` | positive | `system.backup-list` | Read the archive list |
| `backup-preview` | positive | `system.backup-preview` | Inspect the restore preview and warnings |
| `backup-restore` | unavailable | `system.backup-restore` | Moved archive makes restore return 503 |
| `release-status` | positive | `system.release-status` | Inspect the seeded release candidate (read-only) |
| `release-approve` | refusal | `system.release-approve` | Reject incomplete candidate approval with 409 |
| `release-policy` | positive | `system.release-policy` | Save policy and re-read |
| `dependencies-list` | positive | `system.dependencies` | Read dependency versions (read-only) |
| `dependencies-check` | positive | `system.dependencies-check` | Check the synthetic dependency feed |
| `dependencies-approve` | positive | `system.dependencies-approve` | Confirm upgrade approval only |
| `qq-login` | positive | `system.qq-login` | Read the QQ status or explicit unknown state (read-only) |
| `test-send` | unavailable | `system.test-send` | Expect 503 and the send notice |
| `restart` | unavailable | `system.restart` | Restart without supervisor returns 503 |
| `workspace-reset` | unavailable | `system.workspace-reset` | Expect 503 and the reset notice |

## How to get to it (user POV)

Open `/system` (`运维与备份`). In `运行控制` inspect desired state, health, QQ status and optional controls. `备份与还原` holds policy and previews. `更新与依赖` holds release and dependency decisions.

## Driving it with Playwright and WebView2 CDP

Run the [scripted check](README.md) with `--feature models-schedule-and-system`. For the table use the full Chromium recipe.

Match `/api/schedule/tasks` to the running record. Also run `faults-and-unavailable`. Full Chromium uses a disposable archive and a local update feed. Match the backup run to the new archive, preview it, and observe the deliberately missing archive on restore. Compare the dependency listing with the fake feed before and after approval. WebView2 checks the shell banner separately.

## Gotchas

Maintenance, stop and restart lack the managed supervisor here. The optional actions return 503. Restore cannot succeed with the moved archive. A 409 on release approval is refusal. For successful restore compare reopened data after restart. For update handover capture signed candidate, owner retirement and promotion or rollback separately.
