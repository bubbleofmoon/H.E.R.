# Process lifecycle and shutdown

## Sub-features

Track the selected binary, launch profile, creation stamp, loopback listener, disjoint storage and retained proofs. Use the lifecycle commands in [SKILL.md](../SKILL.md).

## How to get to it (user POV)

Use `launch`, `doctor`, the desired drives and `cleanup` in order. For a restart, launch again with new paths and compare the two manifests. This guide has no separate drive slug.

## Driving it with HTTP and raw TCP

The binary accepts `-h` or `--help`. Normal startup requires `--listen` with a literal IPv4 or bracketed IPv6 loopback address and a nonzero port, plus `--model-dir`. Optional flags are `--threads` (1 to 16, default 4), `--max-seconds` (1 to 60, default 60) and `--max-bytes` (65,536 to 4,194,304, default 4,194,304). No environment variable selects the model or address. Invalid, unknown or duplicate startup options exit 2.

Read the startup banner and verify GET /v1/health only after confirming the listener owner. POST /v1/shutdown yields 404. Cleanup compares Windows CIM CreationDate or Linux boot ID and process start ticks before termination. Confirm the port can be rebound and all recorded proof hashes survived.

## Gotchas

The server loads its engine before binding. Missing build support, missing weights, initialization failures and bind failures exit 2. The helper retries bind failures and treats invalid provisioned models as failures. Never stop by executable name.
