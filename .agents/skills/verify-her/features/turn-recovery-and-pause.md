# Paused turn decisions

## Sub-features

Positive, negative/refusal checks

- `GET /api/turns`

- `POST /api/turns/resolve`

## How to get to it (user POV)

Open Recovery, inspect interrupted turns and choose abandon or retry.

## Driving it with HTTP and her-cli

`node .agents/skills/verify-her/scripts/verify-her.mjs drive --state STATE --feature turn-recovery-and-pause`

The stopped fixture receives begun and unknown ledger events. Resolving a bootstrap event imports the ledger. Check two paused SQLite rows and their key, reason, detail and eight hexadecimal code characters in HTTP. Refuse unconfirmed retry of `send-unresolved`. Resolve each subject using `turnId`, `action` and `confirm:true`. Repeated decisions must conflict.

## Gotchas

The code is the first four SHA-256 bytes of the ID in hex. The list is `paused` inside the turns response. Verify `turn_ledger_turns.state` is `resolved`, with `resolution` and `resolution_by`. Only the live bridge applies decisions to events.
