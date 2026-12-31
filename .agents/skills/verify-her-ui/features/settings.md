# Settings registry

## Sub-features

| Catalogue ID | Proof type | Chromium walk | Observation to check |
| --- | --- | --- | --- |
| `registry-list` | positive | `settings.list` | Filter by exact key and inspect its control (read-only) |
| `registry-set` | positive | `settings.set` | Save a draft and verify the effective value |
| `registry-reset` | positive | `settings.reset` | Confirm reset and read the default |
| `websearch-key-pool` | positive | `settings.key-pool` | Validate, reorder and clear a synthetic masked list |
| `security-setting-confirm` | positive | `settings.security-confirm` | Require confirmation for a sensitive change |

## How to get to it (user POV)

Open `/settings` (`全部设置与变更历史`). In `设置索引` use the search field, `按设置分组筛选` or `仅看非默认值`. Choose `详情抽屉` for the setting inspector. `变更历史` filters by key and conversation.

## Driving it with Playwright and WebView2 CDP

Run the [scripted check](README.md) with `--feature conversations-and-settings`. For the table use the full Chromium recipe.

The short drive filters by `security.requirePasswordLocally` and compares its switch with `/api/settings` without editing. Default CDP captures this route. Full Chromium exercises registry writes and the masked key pool. Use `palette.mjs` for keyboard navigation, check `[data-history-entry]` and compare history and effective values after reset or Undo.

## Gotchas

Distinguish a managed password from ordinary editable fields. Do not retain credential values or form payloads. Reconcile uncertain writes by reading. Keep original revisions across refresh and require review before retrying. Verify persistence on restart separately.
