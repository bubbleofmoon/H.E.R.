# Rules

## Sub-features

| Catalogue ID | Proof type | Chromium walk | Observation to check |
| --- | --- | --- | --- |
| `rules-redline-toggle` | positive | `rules.redline-toggle` | Confirm red-line disable and restore |
| `rules-triggered-toggle` | positive | `rules.triggered-toggle` | Toggle and restore the three triggered switches |
| `rules-boundary-toggle` | positive | `rules.boundary-toggle` | Toggle and restore the boundary switch |

## How to get to it (user POV)

Open `/rules` (`规则集`). Find the red line, triggered and boundary switches, then scroll to `最近规则变更`.

## Driving it with Playwright and WebView2 CDP

Run the [scripted check](README.md) with `--feature persona-and-rules`. For the table use the full Chromium recipe.

Compare one named switch per category with `/api/rules` using its label and `aria-checked`. In the full Chromium suite toggle `禁止外发泄露`, confirm disabling, then restore it. For `被冒犯时可回怼拒绝` follow `verifyRuleHistory` in `walk.mjs` to exercise a failed refresh after a committed toggle. The Windows subset has no rule walk.

## Gotchas

Only the full walk writes. Keep red-line confirmation explicit. Check the audit entry and refresh the read alone after a failed follow-up. A second toggle could reverse a committed change.
