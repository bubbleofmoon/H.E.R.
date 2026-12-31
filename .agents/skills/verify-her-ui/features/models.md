# Models and usage

## Sub-features

| Catalogue ID | Proof type | Chromium walk | Observation to check |
| --- | --- | --- | --- |
| `spend-series` | positive | `models.spend-series` | Refresh and locate the usage chart |
| `spend-session` | positive | `models.spend-summary` | Open the conversation ranking |
| `spend-provider` | positive | `models.spend-provider` | Compare provider results with the displayed split (read-only) |
| `spend-attribution` | positive | `models.usage-attribution` | Read attribution alongside usage (read-only) |
| `spend-reset` | positive | `models.spend-reset` | Confirm ledger clear and verify empty tables |
| `spend-turns` | positive | `models.spend-turns` | Open one conversation's turn detail |
| `spend-recent` | positive | `models.spend-recent` | Find the seeded recent usage row (read-only) |
| `model-prices` | positive | `models.spend-prices` | Inspect the current price table (read-only) |
| `model-chain` | positive | `models.view` | Compare the displayed chain to saved routes (read-only) |
| `model-route-override` | positive | `models.set` | Select a conversation route and re-read stored state |
| `model-route-reset` | positive | `models.reset` | Restore inherited ordering |
| `websearch-provider-order` | positive | `models.provider-order` | Reorder, save and reset the search providers |

## How to get to it (user POV)

Open `/models` (`模型与用量`). `模型路由` shows the saved chain, first route and conversation overrides. `用量与花费` shows the timeline, provider split, attribution and turn detail.

## Driving it with Playwright and WebView2 CDP

Run the [scripted check](README.md) with `--feature models-schedule-and-system`. For the table use the full Chromium recipe.

Match the first displayed route with `/api/settings/models`. Default WebView2 captures the route page. Full Chromium edits a conversation override and search provider order, checks the original revision and resets. Select `花费时间序列柱状图`, drill into the seeded session and compare `/api/tokens/turns` with its key. Re-read totals after ledger reset.

## Gotchas

Use synthetic endpoints only. Never capture filled secret editors. A preview can differ from the saved chain. Check effective search bounds, paired cache observations, reasoning included in output and missing usage separately. A fixture price cannot prove billing.
