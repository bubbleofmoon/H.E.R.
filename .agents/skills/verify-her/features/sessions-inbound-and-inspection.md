# Session history and inbound gaps

## Sub-features

Positive, negative/refusal checks

- `GET /api/inbound/gaps`
- `GET /api/inspector/conversations`
- `GET /api/inspector/turn`
- `GET /api/pending`
- `GET /api/qq/login`
- `GET /api/recovery-record`
- `GET /api/sessions`

- `POST /api/inbound/gaps/retry`
- `POST /api/session/clear-history`
- `POST /api/session/reset`
- `POST /api/socialV2/reset`

## How to get to it (user POV)

Open Sessions, inspect a retained turn, then review pending actions and inbound gaps.

## Driving it with HTTP and her-cli

`GET /api/sessions`

Populate two conversations. Page inspector conversations by `conversation`, `before` and `limit`. Fetch a turn by `turnId` and continue with `after`. Compare session reset with `key` set to `K` against clear-history with added `confirm:true`. Verify only clear removes scoped originals. Retry a gap by `conversation` and check recovery records with `component`, `outcome` and `before`.

## Gotchas

Preserve the unrelated session and deduplication evidence. Exercise global reset last and inspect `cleanupPending`. Use only a fake gateway for login state and synthetic approvals for pending work.
