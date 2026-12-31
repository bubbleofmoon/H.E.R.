# Usage reports and capture

## Sub-features

Positive, negative/refusal checks

- `her-cli report`
- `her-cli upstream-capture`

- `GET /api/tokens/by-provider`
- `GET /api/tokens/recent`
- `GET /api/tokens/series`
- `GET /api/tokens/summary`
- `GET /api/tokens/turns`
- `GET /api/usage/attribution`

- `POST /api/tokens/reset`

## How to get to it (user POV)

Inspect provider spend and drill down to a conversation.

## Driving it with HTTP and her-cli

`GET /api/tokens/summary?limit=10`

Seed synthetic usage with a known gap. Compare summary and recent limits, series `hours` and `buckets`, turns `key`, provider totals and attribution `days`. Run `her-cli report --runtime-root R --since 1h --key K --json` against the same time range. Verify absent turns return 404. Check reset last.

## Gotchas

For synthetic requests only, run `upstream-capture arm --runtime-root R --route harness --minutes 1`. Check `status`, `sweep` and `disarm` with `--runtime-root R` and confirm masking. Keep raw captures in scratch. Reports can include an explicit synthetic `--relay-log FILE`.
