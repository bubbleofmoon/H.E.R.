# Turn recovery and pause

Turn recovery and pause lets an operator inspect unfinished or paused turns via `GET /api/turns` without mutating ledger state or replaying sends.

## Sub-features

- `turns-list` returns HTTP `200` with `pausedCount` and structured turn state summaries.

## How to get to it (user POV)

- Open the console Audit / Recovery view to inspect paused turns.
- Send `GET /api/turns` with `x-console-token`.

## Driving it with verify-her

Preconditions:

- `verify-her.mjs doctor --state <state.json>` exits `0`.

- **Read turns summary.** Run `node .agents/skills/verify-her/scripts/verify-her.mjs drive --state <state.json> --feature turn-recovery-and-pause`. Verifies HTTP `200` and records `pausedCount` and top-level response keys.
- **Proof.** Inspect `<evidence-dir>/turn-recovery-and-pause/proof.json`.

## Gotchas

- A seeded empty runtime has `pausedCount: 0`; exercising real paused-turn resolution requires a synthetic interrupted ledger fixture (see Rust `turn_recovery::tests::` and `session_turn_recovery_e2e`).
- Never send unconfirmed retry requests against `send-unresolved` turns.
