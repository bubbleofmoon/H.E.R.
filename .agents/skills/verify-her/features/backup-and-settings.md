# Backup and settings

Backup and settings exposes runtime lifecycle state and scheduled task inventory through `her-cli` even when external gateways are stubbed offline.

## Sub-features

- `lifecycle-status` reports desired and observed state via `her-cli lifecycle status`.
- `tasks-list` reports configured tasks via `her-cli tasks list`.

## How to get to it (user POV)

- Run `her-cli lifecycle status --runtime-root <root>`.
- Run `her-cli tasks list --runtime-root <root>`.
- Open the console System / Schedule pages.

## Driving it with verify-her

Preconditions:

- `verify-her.mjs doctor --state <state.json>` exits `0`.
- `data/lifecycle/desired-state.json` exists in `--run-dir`.

- **Query CLI views.** Run `node .agents/skills/verify-her/scripts/verify-her.mjs drive --state <state.json> --feature backup-and-settings`. Captures exit codes and stdout from both `lifecycle status` and `tasks list`.
- **Proof.** Inspect `<evidence-dir>/backup-and-settings/proof.json`.

## Gotchas

- `her-cli backup restore` modifies the target runtime root and is not run by this read-only smoke journey; use `backup_restore_cli` for destructive restore verification.
- On elevated Windows hosts, protected settings ACL checks are tracked separately in `#785`.
