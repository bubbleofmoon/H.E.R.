# Participation and diagnostics

## Sub-features

| Catalogue ID | Proof type | Chromium walk | Observation to check |
| --- | --- | --- | --- |
| `run-mode` | positive | `behavior.mode` | Change mode using the prior observation |
| `silent` | positive | `behavior.silent` | Select silent then active role |
| `v2-pause` | positive | `behavior.v2-pause` | Pause simulation and check the request flag |
| `v2-resume` | positive | `behavior.v2-resume` | Resume and check the opposite flag |
| `v2-reset` | positive | `behavior.v2-reset` | Confirm reset after the other diagnostics |
| `v2-config` | positive | `behavior.v2-config` | Edit a behavior setting through the registry |
| `feedback-list` | positive | `behavior.feedback` | Refresh and find the seeded feedback |
| `feedback-clear` | positive | `behavior.feedback-clear` | Confirm feedback clearing and re-read |
| `tool-log` | positive | `behavior.tool-log` | Find the seeded tool invocation |
| `tool-log-clear` | positive | `behavior.tool-log-clear` | Clear the tool log and refresh |
| `send-outbox` | positive | `behavior.send-outbox` | Query batches for the chosen conversation |

## How to get to it (user POV)

Open `/behavior` (`参与模式与参数`). Under `模式与参数` choose `选择运行模式`, role and simulation controls. `诊断日志` contains feedback, tool logs and outbox batches.

## Driving it with Playwright and WebView2 CDP

Use the [full-suite recipe](README.md) with `HER_UI_BROWSER=chromium`. Match `behavior.*` checks in both viewports.

Run the Chromium suite. Pair `/api/mode` with the original expected mode and read the resulting selection. Compare `/api/status` after each role or pause change. Use `faults.mjs` for peer races and retired mode repair, `inspection.mjs` for links. For the outbox select the conversation and click `查询批次`. The desktop subset does not run these walks.

## Gotchas

Keep social reset last on its disposable fixture because it invalidates conversation grants. Setting the mode does not prove a new session generation, MCP tool list or bridge turn. Verify those independently.
