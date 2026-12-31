# Maintenance and session reset

## Sub-features

Positive, negative/refusal checks

- `her-cli lifecycle`
- `her-cli stop`

- `POST /api/schedule/lifecycle`

## How to get to it (user POV)

In an isolated supervisor fixture change desired state and inspect maintenance expiry.

## Driving it with HTTP and her-cli

`her-cli lifecycle status --runtime-root R`

Run `her-cli lifecycle status --runtime-root R`. Compare `POST /api/schedule/lifecycle` with `state`, `reason`, `confirm:true` and optional maintenance `minutes` against `lifecycle set maintenance --minutes 5 --confirm --expected-revision N --by verifier --reason fixture --runtime-root R`. Retry a stale revision and check the file did not change. Also test running and stopped.

## Gotchas

Use only owned dummy children for `lifecycle guard --runtime-root R -- ABSOLUTE_EXE`. On separate fixtures compare `stop` and `lifecycle stop` with `--confirm` and optional `--with-dependencies`. Test `lifecycle stop-supervisor` and `lifecycle reset-sessions` with `--runtime-root R --confirm`. Check stopped-state enforcement and retained history.
