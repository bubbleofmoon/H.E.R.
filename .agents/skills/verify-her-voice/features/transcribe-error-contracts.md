# Transcription refusals

## Sub-features

Exercise length parsing, transfer encoding, empty and incomplete bodies, invalid SILK framing and other audio formats. Check the exact single-field JSON error and follow-up health.

## How to get to it (user POV)

Run `node $tool drive --state $state --feature transcribe-error-contracts` against either live profile. Inspect `actions.jsonl` for each refusal.

## Driving it with HTTP and raw TCP

Send POST /v1/transcribe over TCP. Omit Content-Length for 411 `length_required`. Expect 400 for `invalid_content_length`, `conflicting_content_length`, `chunked_not_supported`, `empty_body` and `incomplete_body` with their respective inputs. Half-close the short body so the server sees EOF.

Send arbitrary bytes, a truncated SILK packet, broken JSON, incomplete multipart data and a valid PCM WAV. Each returns 400 `{"error":"invalid_silk"}`. The component profile also sends valid SILK to reach 503 `engine_unavailable`. Finish with GET /v1/health.

## Gotchas

The server ignores Content-Type and rejects any Transfer-Encoding. It decodes raw body bytes as SILK. An engine failure maps to 500 `transcription_failed`. This drive does not inject a recognizer failure.
