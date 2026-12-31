# Console status and mode

## Sub-features

Positive checks

- `GET /api/health`
- `GET /api/socialV2/activity`
- `GET /api/status`

- `POST /api/mode`
- `POST /api/role-mode`
- `POST /api/socialV2/activity`

## How to get to it (user POV)

Open Overview, change participation mode and check the activity switch.

## Driving it with HTTP and her-cli

`node .agents/skills/verify-her/scripts/verify-her.mjs drive --state STATE --feature console-status-and-mode`

The drive reads mimic, posts `{"mode":"chatonly"}`, compares status and `data/mode.json`, checks credential rotation and returns to mimic.

## Gotchas

Read mode from status. There is no GET mode route. Manually test `closed-agent` with `closedAgentPreset`, role `active` and `silent`, and a boolean `paused` with a stale `expected`. Reject retired `reserved`.
