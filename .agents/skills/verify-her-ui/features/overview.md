# Overview

## Sub-features

| Catalogue ID | Proof type | Chromium walk | Observation to check |
| --- | --- | --- | --- |
| `refresh-status` | positive | `overview.refresh` | Refresh and compare the returned mode |
| `activity-log` | positive | `overview.activity` | Read the recent activity count or empty state (read-only) |
| `dark-mode` | positive | `overview.dark` | Toggle dark mode and restore the original theme |
| `pending-items` | positive | `overview.pending` | Find the seeded request and owner instruction (read-only) |
| `quota-backoff-status` | positive | `overview.quota-backoff` | Distinguish normal quota from backoff (read-only) |

## How to get to it (user POV)

Open `/` and find `总览`. Use `立即刷新`, the theme button in the header and `待处理审批与提问`. The saved mode sits above `全局参与模式`.

## Driving it with Playwright and WebView2 CDP

Run the [scripted check](README.md) with `--feature overview-and-auth`. For the table use the full Chromium recipe.

Run `overview-and-auth` first on a fresh root. Compare the selected mode with the machine read of `/api/status` and `data/mode.json`. The full walk toggles the theme twice and checks seeded pending text. Use `faults.mjs` for out-of-order snapshots and partial pending sources. Default Windows CDP captures this route and exercises the login banner.

## Gotchas

An empty pending panel proves no seeded approval. Keep gateway readiness, silence, pause and quota separate. To prove a decision, correlate a synthetic owner action with the queue and a single delivery receipt.
