# Lifecycle and task diagnostics

## Sub-features

Positive checks

- `her-cli lifecycle`
- `her-cli process`
- `her-cli stop`
- `her-cli tasks`

## How to get to it (user POV)

Inspect the selected runtime from a terminal and compare the console owner with Overview.

## Driving it with HTTP and her-cli

`node .agents/skills/verify-her/scripts/verify-her.mjs drive --state STATE --feature cli-lifecycle-and-diagnostics`

The drive runs `report --help`, `lifecycle status`, `tasks list` and `tasks runs --task backup --limit 5`. Runtime commands take `--runtime-root R`. Compare the held owner PID and desired state file with CLI JSON, then compare task IDs with Rust. Before reading history the drive writes a synthetic memory, triggers the backup job and waits for success. Require the same `runId`, `taskId` and `succeeded` state in CLI history.

## Gotchas

For manual checks use `lifecycle assert-running --wait DURATION` and `process identify --pid PID`. Compare `process match --pid PID --program EXE` with optional `--script FILE` and `process check --pid PID --start STAMP` using the native CLI stamp. A headless console alone cannot prove live readiness.
