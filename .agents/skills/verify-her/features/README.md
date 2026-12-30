# HER verification map

Maintained source for verifying user-facing HER console and CLI behavior through `.agents/skills/verify-her/scripts/verify-her.mjs`.

## Baseline preconditions

- Build `her-ui` (`npm --prefix her-ui run build`) and `her-cli` (`HER_REQUIRE_UI_DIST=1`) from the same commit.
- Launch with a fresh `--run-dir` and a separate persistent `--evidence-dir`.
- Require `doctor` to exit `0` with matching `pid`, `port`, and HTTP `200` on `/api/status`.
- Never drive a runtime not started by the current verification run.

## Driving conventions

- Run HTTP and CLI journeys via `node .agents/skills/verify-her/scripts/verify-her.mjs drive --state <state.json> --feature <id>`.
- Treat route paths, headers (`x-console-token`), and CLI flags as literal.
- Restore mutated settings or mode before finishing the journey when reusing the instance.
- Keep proof artifacts in `--evidence-dir`; remove only `--run-dir` in `cleanup`.

## Proof and skip reporting

- Capture action, HTTP status or CLI exit code, before/after state, and an independent file/CLI read.
- Report unreachable paths with the exact command and unmet precondition.
- Never report a skipped browser or Windows desktop check as covered by a headless HTTP/CLI run.

## Features

- [Console status and mode](./console-status-and-mode.md) covers `/api/status`, `/api/mode`, and `data/mode.json` verification.
- [Conversation admission](./conversation-admission.md) covers `her-cli conversation admit` and `remove` with checked settings store (`/api/settings`) verification.
- [Turn recovery and pause](./turn-recovery-and-pause.md) covers `/api/turns` read-only inspection and paused-turn counts.
- [Backup and settings](./backup-and-settings.md) covers `her-cli lifecycle status` and `her-cli tasks list` against a disposable runtime.
