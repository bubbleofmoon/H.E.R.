# Settings history and undo

## Sub-features

Positive checks

- `settings/registry/access.rs`
- `settings/registry/alerts.rs`
- `settings/registry/media.rs`
- `settings/registry/memory.rs`
- `settings/registry/model.rs`
- `settings/registry/prompt.rs`
- `settings/registry/reply.rs`
- `settings/registry/rules.rs`
- `settings/registry/schedule.rs`
- `settings/registry/secrets.rs`
- `settings/registry/send.rs`
- `settings/registry/stickers.rs`
- `settings/registry/tools.rs`
- `settings/registry/voice.rs`
- `settings/registry/wake.rs`

- `GET /api/audit/recent`
- `GET /api/rules`
- `GET /api/settings`
- `GET /api/settings/conversations`
- `GET /api/settings/history`
- `GET /api/settings/models`
- `GET /api/socialV2/config`

- `POST /api/audit/undo`
- `POST /api/rules/toggle`
- `POST /api/settings/conversation/reset`
- `POST /api/settings/conversation/set`
- `POST /api/settings/reset`
- `POST /api/settings/schedule`
- `POST /api/settings/set`
- `POST /api/settings/undo`
- `POST /api/socialV2/config`

## How to get to it (user POV)

Open Settings, change message wake quiet time and undo the recorded change.

## Driving it with HTTP and her-cli

`node .agents/skills/verify-her/scripts/verify-her.mjs drive --state STATE --feature settings-and-audit-undo`

The drive writes `reply.wakeQuietMs` with `expectedRevision`. Compare the effective value with `settings.value` in `data/settings.db` and the binding in `config/config.json`. Match the newest filtered history entry, submit its numeric `entry` for undo and verify the next audit row. Capture recent console audit IDs before the write. Require a fresh successful POST record after each operation with distinct IDs for set and undo.

Read admitted conversations and model routes. Send `conversation`, `setting`, `value` and the original `expectedRevision`, then reset without `value`. Check inheritance, history and refusal after admission removal. Exercise `conversation.route`, `conversation.automaticVisualInput`, `conversation.search`, `conversation.voiceTranscription`, `conversation.voiceTts`, `conversation.forwardLongReplies` and `conversation.temporary`.

## Gotchas

Startup moves registry values out of config. File undo takes `id`, setting undo takes `entry`. Manually check reset, a stale revision, linked timing with `expectedTiming`, and rule `id`, `enabled` and `confirm`. Compare configured and effective rule switches. For each registry file check defaults, bounds, stored overrides and redaction. A `storeError` invalidates the read.

Use only loopback model fixtures. Check route order, capabilities, budgets and pricing separately. Use synthetic credential material in memory only and verify `expectedEndpoint` conflicts without saving returned secrets.
