# Unsupported operations and malformed input

## Sub-features

Unavailable, negative/refusal checks

- `POST /api/test-send`
- `POST /api/workspace/reset`

## How to get to it (user POV)

Try the optional test message and workspace reset actions in System.

## Driving it with HTTP and her-cli

`node .agents/skills/verify-her/scripts/verify-her.mjs drive --state STATE --feature unavailable-endpoints-and-refusals`

Expect 503 and `this operation is not available in the selected runtime yet` for `POST /api/test-send` with `kind`, `id` and `message` and `POST /api/workspace/reset` with `confirm:true`. Expect 400 for malformed JSON and a missing setting, 404 for `GET /api/schedule/unknown` and retired `GET /api/tasks`, and 405 for `POST /api/schedule/history`.

## Gotchas

These two optional buttons never prove delivery or reset. An arbitrary unsupported top-level operation can also return 503. Use the schedule sub-router for unambiguous 404 and 405 coverage.
