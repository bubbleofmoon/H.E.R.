# Personas, playbooks and skills

## Sub-features

Positive, negative/refusal checks

- `GET /api/evolution/ledger`
- `GET /api/evolution/summary`
- `GET /api/personas`
- `GET /api/personas/item`
- `GET /api/personas/suggestions`
- `GET /api/personas/wake-words`
- `GET /api/playbooks/proposals`
- `GET /api/skills`

- `POST /api/personas/approve`
- `POST /api/personas/assign`
- `POST /api/personas/auto-rules`
- `POST /api/personas/create`
- `POST /api/personas/delete`
- `POST /api/personas/duplicate`
- `POST /api/personas/suggestions/approve`
- `POST /api/personas/suggestions/recover`
- `POST /api/personas/suggestions/reject`
- `POST /api/personas/suggestions/undo`
- `POST /api/personas/update`
- `POST /api/personas/wake-words/undo`
- `POST /api/playbooks/approve`
- `POST /api/playbooks/propose`
- `POST /api/playbooks/reject`
- `POST /api/playbooks/rollback`
- `POST /api/skills/approve`
- `POST /api/skills/probe`
- `POST /api/skills/reject`
- `POST /api/skills/rollback`

## How to get to it (user POV)

Create a persona, review proposed edits and inspect the evolution ledger.

## Driving it with HTTP and her-cli

`GET /api/personas`

Create a named persona with core text. Retrieve `item?id=...`, update, approve a version and assign by `conversation` and `persona`. Compare wake words before and after undo. Duplicate and delete the unused copy. Filter suggestions by `personaId` and `status`, then approve, reject or undo separate candidates. Inspect automatic rules and recover an interrupted publication.

## Gotchas

Propose `target` and `proposedText` with synthetic evaluation. Compare approval and rollback with the effective prompt. Check a Tier 3 refusal in ledger and summary. Use an isolated asynchronous worker for invariant and domain probes, decide by `skillId` and reject live turn probes.
