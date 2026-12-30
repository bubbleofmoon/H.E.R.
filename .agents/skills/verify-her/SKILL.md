---
name: verify-her
description: "Launch, health-check, drive, capture proof from, and clean up an isolated HER console (`her-cli --console-serve`) and CLI runtime. Use when verifying console routes, mode transitions, conversation admission, turn recovery views, or lifecycle CLI commands without touching production or live QQ/model/TTS services."
---

# Verify HER

Drives the real `her-cli` binary against a disposable runtime root on a loopback ephemeral port with `HER_TEST_BLOCK_PUBLIC_HOSTS=1`. Never targets production (`C:/qqbot`) or live QQ/model/TTS services.

For full browser UI checks, use the existing Playwright suite in `her/tests/ui` (`npm --prefix her/tests/ui test`, see `her-ui/AGENTS.md` and `docs/agents/rust-validation.md`).

## Launch

Build `her-ui` (`npm --prefix her-ui run build`) and `her-cli` (`HER_REQUIRE_UI_DIST=1`, `cargo build --locked --manifest-path her/Cargo.toml --bin her-cli`) through the host slot first (on the configured remote builder when working from a thin local workstation).

Then start an isolated console instance:

```sh
node .agents/skills/verify-her/scripts/verify-her.mjs launch \
  --cli <path-to-her-cli> \
  --run-dir <disposable-run-dir> \
  --evidence-dir <persistent-evidence-dir> \
  --state <disposable-run-dir>/state.json
```

`launch` refuses protected paths (`C:/qqbot`, inherited `HER_INSTALL_ROOT` / `HER_RUNTIME_ROOT`, or paths overlapping `--evidence-dir`) and non-empty `--run-dir` before writing anything. `--state` must be a dedicated file placed directly inside `--run-dir` or `--evidence-dir`, and cannot use reserved basenames (`.verify-her-owned.json`, `console.stderr.log`, `proof.json`, `console-status-and-mode`, `conversation-admission`, `turn-recovery-and-pause`, or `backup-and-settings`). It writes `.verify-her-owned.json`, seeds `config/config.json`, `dependencies.json` (loopback port `1` stubs), `data/mode.json`, `data/social-v2.json`, `data/lifecycle/desired-state.json` (`DesiredRecord` v1), `resources/audio`, and `user/dsh`, chooses an ephemeral loopback port on `127.0.0.1`, launches `her-cli --runtime-root <dir> --console-serve --console-port <port>` (`detached: true`, `windowsHide: true`), waits until `GET /api/health` returns `ok: true` with matching `pid` and `port`, and confirms authenticated `GET /api/status` returns HTTP `200` (terminating the child if startup fails).

## Doctor

Run this read-only check before driving or whenever behavior looks unexpected:

```sh
node .agents/skills/verify-her/scripts/verify-her.mjs doctor \
  --state <disposable-run-dir>/state.json
```

Checks recorded PID liveness, disposable runtime root presence, `GET /api/health` matching `pid` and `port`, and authenticated `GET /api/status` returning HTTP `200`. Exits `0` only when all checks pass.

## Drive

Read [features/README.md](./features/README.md) first, then drive a mapped feature through real HTTP routes and `her-cli` commands:

```sh
node .agents/skills/verify-her/scripts/verify-her.mjs drive \
  --state <disposable-run-dir>/state.json \
  --feature console-status-and-mode
```

Mapped features:
- `console-status-and-mode` ([features/console-status-and-mode.md](./features/console-status-and-mode.md))
- `conversation-admission` ([features/conversation-admission.md](./features/conversation-admission.md))
- `turn-recovery-and-pause` ([features/turn-recovery-and-pause.md](./features/turn-recovery-and-pause.md))
- `backup-and-settings` ([features/backup-and-settings.md](./features/backup-and-settings.md))

Two instances can run side by side as long as each uses a unique `--run-dir`, `--evidence-dir`, and `--state` file; never share a runtime root between concurrent runs.

## Evidence

Each `drive` writes `<evidence-dir>/<feature>/proof.json`, and `launch` captures `<evidence-dir>/console.stderr.log`.

Proof standards:
- Drive real HTTP routes (`x-console-token`) and real `her-cli` subcommands, never test-only endpoints or direct internal state setters.
- Capture both before and after states plus an independent second view (`data/mode.json`, `config/config.json`, or CLI JSON output).
- Verify side effects are strictly inside `--run-dir` and no external hosts are contacted (`HER_TEST_BLOCK_PUBLIC_HOSTS=1`, stubbed `dependencies.json`).

## Cleanup

Stop only the PID recorded in `--state` and delete only `--run-dir`. Proof artifacts in `--evidence-dir` survive teardown:

```sh
node .agents/skills/verify-her/scripts/verify-her.mjs cleanup \
  --state <disposable-run-dir>/state.json
```

Never kill processes by name or pattern. Always run `cleanup` even after a failed drive.

## Helpers

- [scripts/verify-her.mjs](./scripts/verify-her.mjs): zero-dependency Node ESM helper implementing `launch`, `doctor`, `drive`, and `cleanup`.

## Stand-in Gaps

- This helper exercises the headless console HTTP API and `her-cli` against a disposable Linux/Windows runtime root. It does **not** prove Windows WebView2 desktop window creation, tray behavior (`docs/release-smoke.md`), elevated protected-settings ACLs, or real QQ/model/TTS transport.
