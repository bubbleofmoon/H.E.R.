# Console status and mode

Console status and mode lets an operator inspect runtime readiness via `/api/status` and switch the active participation mode via `/api/mode` while persisting the selection to `data/mode.json`.

## Sub-features

- `status-read` returns HTTP `200` with current runtime status and quota backoff data.
- `mode-switch` transitions from `mimic` to `chatonly` via `POST /api/mode`.
- `mode-restore` restores `mimic` via `POST /api/mode` and persists the change.

## How to get to it (user POV)

- Open the console Overview / Behavior header to read status and change the participation mode.
- Send `GET /api/status` and `POST /api/mode` with `x-console-token`.

## Driving it with verify-her

Preconditions:

- `verify-her.mjs doctor --state <state.json>` exits `0`.
- Seeded `data/mode.json` starts at `{"mode":"mimic"}`.

- **Read initial status.** Run `node .agents/skills/verify-her/scripts/verify-her.mjs drive --state <state.json> --feature console-status-and-mode`. The helper reads `GET /api/status` (HTTP `200`) and `data/mode.json` before mutating.
- **Switch to chatonly.** Sends `POST /api/mode` with `{"mode":"chatonly"}` (HTTP `200`), then checks both `GET /api/status` and `data/mode.json` show `chatonly`.
- **Restore mimic.** Sends `POST /api/mode` with `{"mode":"mimic"}` (HTTP `200`), then checks both `GET /api/status` and `data/mode.json` show `mimic`.
- **Proof.** Inspect `<evidence-dir>/console-status-and-mode/proof.json` for `beforeModeFile`, `afterChatModeFile`, `afterRestoreModeFile`, and all HTTP status codes.

## Gotchas

- `GET /api/status` requires `data/social-v2.json` to exist; missing state returns HTTP `503`.
- A `mode` transition rotates conversation tokens inside `data/social-v2.json`.
- Headless verification does not test WebView2 UI controls; pair with `her/tests/ui` for browser interaction proof.
