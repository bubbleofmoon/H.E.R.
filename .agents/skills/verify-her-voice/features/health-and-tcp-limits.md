# Health and TCP limits

## Sub-features

Cover the ready state, unknown routes, shutdown refusal, wrong methods, malformed HTTP, header and body limits, worker saturation and recovery. See `her-voice/src/server.rs`.

## How to get to it (user POV)

After launch and doctor, run `node $tool drive --state $state --feature health-and-tcp-limits`. Keep other clients off this listener.

## Driving it with HTTP and raw TCP

GET /v1/health must return 200 with `{"ok":true,"ready":true,"status":"ok"}`. GET /v1/missing and POST /v1/shutdown return 404 `not_found`. POST /v1/health and GET /v1/transcribe return 405 `method_not_allowed`.

Use raw TCP for an unfinished head, bad request line, invalid UTF-8, unsupported HTTP version and malformed header. Expect 400 with the matching error. Fill 8,192 bytes without a header terminator for 431 `headers_too_large`. Declare 4,194,305 bytes for 413 `payload_too_large`. Declare exactly 4,194,304 and half-close to get 400 `incomplete_body`.

Open 16 idle connections. The seventeenth receives 503 `busy`. The others reach the ten-second read deadline and receive 408 `request_timeout`. Repeat the health check after they close.

## Gotchas

The header deadline and body deadline share one clock. A non-ready engine would return health 503 with `ok` and `ready` false and `status` equal to `unavailable`. Missing weights prevent startup entirely. The busy response is a separate contract.
