# Memory and knowledge

## Sub-features

| Catalogue ID | Proof type | Chromium walk | Observation to check |
| --- | --- | --- | --- |
| `memory-forget` | refusal | `memory.forget` | Confirm forget without a conversation grant, expect 403 |
| `memory-search` | refusal | `memory.search` | Search without the grant, expect 403 |
| `memory-preview` | refusal | `memory.preview` | Request recall preview, expect 403 |
| `memory-write` | refusal | `memory.write` | Submit a synthetic fact, expect 403 |
| `memory-index` | refusal | `memory.index` | Request index terms, expect 403 |
| `memory-archive` | positive | `memory.archive` | Archive and unarchive the seeded row, check both flags |
| `memory-migration-status` | positive | `memory.migration-status` | Read database presence and migration stages (read-only) |
| `memory-migration-run` | positive | `memory.migration-run` | Run a limited batch and inspect progress |
| `people-cards-list` | positive | `memory.people-cards-list` | Refresh the seeded people list (read-only) |
| `people-cards-detail` | positive | `memory.people-cards-detail` | Choose one person and inspect the evidence (read-only) |
| `people-cards-approve` | positive | `memory.people-cards-approve` | Approve and reject separate pending cards |
| `people-cards-correct` | positive | `memory.people-cards-correct` | Replace a fact and verify the new version |
| `people-cards-affinity` | positive | `memory.people-cards-affinity` | Set, pin and reset affinity |
| `slang-tabs` | positive | `memory.slang-tabs` | Visit each slang status filter |
| `slang-list` | positive | `memory.slang-list` | Inspect the visible entries and source information |
| `slang-confirm` | positive | `memory.slang-confirm` | Confirm a candidate |
| `slang-edit` | positive | `memory.slang-edit` | Edit a definition and check the saved text |
| `slang-reject` | positive | `memory.slang-reject` | Reject a candidate |
| `slang-delete` | positive | `memory.slang-delete` | Delete an isolated entry |
| `slang-restore` | positive | `memory.slang-restore` | Return a rejected entry to candidates |
| `slang-batch-research` | refusal | `memory.slang-batch-research` | Request research while disabled, expect 400 |
| `slang-batch-confirm` | positive | `memory.slang-batch-confirm` | Confirm the selected candidates |
| `slang-batch-reject` | positive | `memory.slang-batch-reject` | Reject the selected batch |
| `slang-batch-delete` | positive | `memory.slang-batch-delete` | Delete only the selected entries |
| `slang-extract` | refusal | `memory.slang-extract` | Request extraction while disabled, expect 400 |
| `slang-add` | positive | `memory.slang-add` | Add a synthetic term |
| `slang-settings` | positive | `memory.slang-config` | Save and re-read learning thresholds |
| `stickers-list` | positive | `memory.stickers-list` | Inspect the seeded collection |
| `stickers-sync` | positive | `memory.stickers-sync` | Sync against the fake gateway |
| `stickers-note` | positive | `memory.stickers-note` | Save a local note |
| `stickers-remark` | positive | `memory.stickers-remark` | Send a remark to the fake gateway |
| `stickers-preview` | unavailable | `memory.stickers-preview` | Missing image returns 500 |
| `stickers-send` | unavailable | `memory.stickers-send-policy` | Read policy only, no send control proof (read-only) |
| `stickers-collect` | unavailable | `memory.stickers-collect` | Missing message returns 500 |
| `voice-refresh` | positive | `memory.voice-list` | Probe and find the synthetic audio file |
| `voice-send` | unavailable | `memory.voice-send` | Check preflight and send separately, missing ffprobe permits 400 |

## How to get to it (user POV)

Open `/memory` (`记忆与知识`). Use `记忆库` for target, search, archive and migration. `人物印象卡` contains review and affinity. `黑话词库` separates `候选词`, `已确认` and `已拒绝`. `表情包与语音` contains sticker and audio controls.

## Driving it with Playwright and WebView2 CDP

Use the [full-suite recipe](README.md) with `HER_UI_BROWSER=chromium`. Match `memory.*` checks in both viewports.

Use the populated Chromium suite. Select `选择记忆库目标会话` before submitting. Check the exact action response, then read archive flags, migration progress or card versions. Verify approval and rejection on distinct people. Use `#card-affinity-score` through pin and reset. Select visible slang rows before batch actions. For audio compare the two `dryRun` values and correlate success with fake gateway and outbox receipts. Neither Windows subset supplies this full walk.

## Gotchas

The five 403s are capability refusals. Archive has its own successful contract. Disabled slang returns 400. The missing sticker image and message yield 500. Sticker policy text cannot establish a send. Voice allows 200 or an ffprobe-specific 400, so classify conservatively until both success and delivery have receipts. Use only synthetic data. A migration step alone cannot establish complete indexing.
