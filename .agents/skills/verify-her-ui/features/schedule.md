# Schedule and task runs

## Sub-features

| Catalogue ID | Proof type | Chromium walk | Observation to check |
| --- | --- | --- | --- |
| `schedule-upcoming` | positive | `schedule.upcoming` | Read upcoming entries and available actions (read-only) |
| `reminder-new` | positive | `schedule.reminder-new` | Create a synthetic reminder |
| `reminder-pause` | positive | `schedule.reminder-pause` | Pause and resume the same ID |
| `reminder-edit` | positive | `schedule.reminder-edit` | Edit the selected reminder and re-read |
| `reminder-cancel` | positive | `schedule.reminder-cancel` | Cancel and verify removal |
| `job-run` | positive | `schedule.job-run` | Submit a backup task and track its accepted ID |
| `reminder-history` | positive | `schedule.reminder-history` | Inspect reminder history |
| `reminder-approval-approve` | positive | `schedule.reminder-approval-approve` | Approve the selected group request |
| `reminder-approval-deny` | positive | `schedule.reminder-approval-deny` | Deny another group request |
| `run-history` | positive | `schedule.run-history` | Find the accepted run in history |
| `run-log` | positive | `schedule.run-log` | Open the log for that exact run |
| `windows-tasks` | positive | `schedule.windows` | Read legacy task dispositions or the explicit empty state (read-only) |

## How to get to it (user POV)

Open `/schedule` (`日程与任务`). In `即将执行与提醒` search `搜索日程 ID、会话或动作`, then use `新建提醒` or a pending row. In `任务运行历史` filter by task, expand logs and load earlier runs.

## Driving it with Playwright and WebView2 CDP

Run the [scripted check](README.md) with `--feature models-schedule-and-system`. For the table use the full Chromium recipe.

Compare `/api/schedule` with the upcoming panel. For the full Chromium walk choose a target and time, create, pause, resume, edit and cancel. Track the exact run ID from the backup action into history and logs. Follow `schedule.mjs`, `backupTiming.mjs` and `timingRestore.mjs` for shared timing conflicts, Undo and restart. Default desktop CDP covers a schedule subset.

## Gotchas

Use separate approval rows for approve and deny. HTTP 202 proves acceptance only. Delivery requires independent fake-world evidence. Preserve the original digest time, backup time and check minute together across filtering. A stale editor must review the current triple before a retry.
