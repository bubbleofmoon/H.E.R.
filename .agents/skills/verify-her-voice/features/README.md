# Voice feature index

Use the [launch and evidence instructions](../SKILL.md) first. Run `node $tool drive --state $state --feature <slug>` for each scripted row.

| Slug or command | Surface | Prerequisite |
| --- | --- | --- |
| [health-and-tcp-limits](health-and-tcp-limits.md) | GET /v1/health, route and method errors, parsing, sizes, concurrency and timeout | Live server |
| [transcribe-error-contracts](transcribe-error-contracts.md) | POST /v1/transcribe, framing, invalid audio, JSON, multipart and WAV refusals | Live server |
| [transcribe-offline-model](transcribe-offline-model.md) | WAV refusal, valid SILK v3, timing and structured output | Sherpa binary and local model |
| [installer-offline-contract](installer-offline-contract.md) | Installer parameters, offline inputs, staging and refusal cleanup | Checkout and Windows PowerShell for execution |
| [launch, doctor, cleanup](process-lifecycle-and-shutdown.md) | CLI validation, startup, ownership, shutdown and restart | Separate lifecycle commands |

A live server can be the candidate with Sherpa or the explicitly selected component fixture. Without either, HTTP drives are blocked. Check the profile in every proof.
