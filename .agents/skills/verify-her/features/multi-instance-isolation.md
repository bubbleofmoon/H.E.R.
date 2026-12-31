# Two simultaneous consoles

## Sub-features

Positive, negative/refusal checks

- `GET /api/health`
- `GET /api/status`

- `POST /api/mode`

## How to get to it (user POV)

Compare Overview for two separately launched installations.

## Driving it with HTTP and her-cli

`node .agents/skills/verify-her/scripts/verify-her.mjs drive --state STATE --feature multi-instance-isolation`

The drive creates a peer with different runtime, install, owner, credential, PID and port. Both doctors match health. Crossed headers must fail. Switch only the peer to chatonly and verify the primary status and byte-identical mode file.

## Gotchas

The peer has its own manifest and cleanup receipt. Never share a run directory between concurrent drives.
