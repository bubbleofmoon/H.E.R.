# Conversation admission and access

## Sub-features

Positive, negative/refusal checks

- `her-cli conversation`

- `GET /api/whitelist`

- `POST /api/authorize/read`
- `POST /api/conversations/scope`
- `POST /api/whitelist`

## How to get to it (user POV)

In Conversations add a group to the served list, then remove it.

## Driving it with HTTP and her-cli

`node .agents/skills/verify-her/scripts/verify-her.mjs drive --state STATE --feature conversation-admission-and-access`

The drive submits `conversation`, `action` (`admit` or `remove`) and `confirm:true`. Check `allowGroups`, checked `allow.groups` and `rollout.rustGroups`, then `authorize/read` with the conversation key and current token. Removal must rotate the saved generation and refuse the old read.

## Gotchas

The synthetic conversation exists before admission. Its presence alone proves nothing. For a synthetic private key `K`, repeat with `her-cli conversation admit K --runtime-root R --confirm` and `her-cli conversation remove K --runtime-root R --confirm`. Check denial precedence and omitted confirmation. Live convergence needs a gateway fixture.
