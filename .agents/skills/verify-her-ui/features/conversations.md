# Conversations

## Sub-features

| Catalogue ID | Proof type | Chromium walk | Observation to check |
| --- | --- | --- | --- |
| `sessions-view` | positive | `conversations.list` | Select the seeded session and verify its key (read-only) |
| `session-reset` | positive | `conversations.session-reset` | Confirm reset and re-read the selected session |
| `session-scope` | positive | `conversations.scope` | Add then remove a synthetic admission |
| `initial-prompt-load` | positive | `conversations.initial-load` | Load the initial prompt in the inspector |
| `initial-prompt-save` | positive | `conversations.initial-save` | Save and reopen the conversation prompt |
| `initial-prompt-delete` | positive | `conversations.initial-delete` | Delete and confirm the prompt disappears |
| `wake-state` | positive | `conversations.wake-state` | Inspect a single wake state |
| `wake-now` | positive | `conversations.wake-now` | Wake the selected conversation |
| `wake-state-all` | positive | `conversations.wake-states-all` | Refresh all social states and find the group (read-only) |
| `conversation-settings-list` | positive | `conversations.settings-list` | Inspect inherited and overridden values (read-only) |
| `conversation-automatic-visual-input` | positive | `conversations.automatic-visual-input` | Opt out, reopen, reset and check the peer |
| `conversation-setting-set` | positive | `conversations.settings-set` | Save a scoped preference with its original revision |
| `conversation-reset` | positive | `conversations.settings-reset` | Remove the override and check inheritance |

## How to get to it (user POV)

Open `/conversations` (`会话`). Search `搜索会话名、ID、人设、路由`, filter by group, then activate the row. The conversation inspector offers `互动与状态`, `恢复与队列` and `单会话设置`. `添加会话` changes admission.

## Driving it with Playwright and WebView2 CDP

Run the [scripted check](README.md) with `--feature conversations-and-settings`. For the table use the full Chromium recipe.

Match the row and `已允许` against `/api/socialV2/states` and `allow.groups` in `/api/settings`. For edits use the populated suite and the `右侧详情检视抽屉` complementary region. Reopen the same key, verify the stored override, reset and recheck the peer. `inspection.mjs` checks retained timelines, paging, drafts and focus return. Both desktop profiles exercise visual input.

## Gotchas

Admission and session existence differ. Confirm effective live scope with a synthetic ingress before claiming activation. Preserve original edit revisions. Inheritance, explicit null and effective model eligibility differ. Check an opt-out against a synthetic model request separately.
