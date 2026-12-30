# Conversation admission

Conversation admission adds or removes a single conversation key (`group:<id>` or `private:<id>`) in both its allow list and `rollout.rustGroups` atomically through `her-cli conversation`.

## Sub-features

- `conversation-admit` adds a group key to the active runtime's config.
- `conversation-remove` removes the same group key from the active runtime's config.

## How to get to it (user POV)

- Run `her-cli conversation admit <key> --runtime-root <root> --confirm`.
- Run `her-cli conversation remove <key> --runtime-root <root> --confirm`.
- Edit scope settings in the console Conversations page.

## Driving it with verify-her

Preconditions:

- `verify-her.mjs doctor --state <state.json>` exits `0`.
- `4202` is absent from `allow.groups` and `group:4202` is absent from `rollout.rustGroups`.

- **Admit and remove.** Run `node .agents/skills/verify-her/scripts/verify-her.mjs drive --state <state.json> --feature conversation-admission`. Captures `admitExit`, `removeExit`, structured JSON outputs (`changed`, `revoked`, `liveRestart`, `scope`), and console `/api/status` HTTP checks after each step.
- **Proof.** Inspect `<evidence-dir>/conversation-admission/proof.json`.

## Gotchas

- Both subcommands require `--confirm`; omitting it fails closed.
- Effective `rollout.rustGroups` and allow-list mutations persist in the checked settings store (not raw `config/config.json` once settings are initialized), so verify via CLI JSON output or `/api/settings` rather than reading `config/config.json` alone.
- Never pass a production runtime root to `verify-her.mjs`.
