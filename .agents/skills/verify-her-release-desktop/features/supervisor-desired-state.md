# Supervisor and desired state

## Sub-features

`her/src/lifecycle_cli.rs` and `lifecycle.rs` separate desired state from supervisor, console and live ownership. `supervisor.rs` reconciles residents, maintenance and rollout. `health_check.rs` reports desired, supervisor, console and gateway verdicts plus configured peers.

## How to get to it (user POV)

Check status before stopping the bot. A confirmed stop must remain possible when config cannot load. From a healthy disposable installation, requesting Restart twice should show the queued request, retirement of the old console and reconnection to the replacement.

## Driving it with Windows fixtures and herupdate

Run `node $helper drive --state $state --feature supervisor-desired-state`. In `her-cli lifecycle status --runtime-root R` check free owners and compare `desired.record` with `data/lifecycle/desired-state.json`. Set running via `lifecycle set running --expected-revision N --runtime-root R`. Require a stale confirmed maintenance write to exit 3 and unconfirmed `stop` to exit 2 without changing bytes. With malformed config require `lifecycle assert-running --runtime-root R --wait 0s` to exit 1 with failed parts. Status still works. `stop --runtime-root R --confirm` advances the revision and writes stopped. Verify intent and applied rows in `data/lifecycle/audit.jsonl`, restore config and reject an external image for `supervise --runtime-root I/runtime`.

For separate resident work use the guarded temp allocator and hidden candidate in `scripts/lifecycle/test-console-restart.py CANDIDATE` and `test-stop-broken-config.py CANDIDATE`. Compare PID, start, image, owner file and loopback health before and after. Exercise both `her-cli supervise --runtime-root R` and `her.exe supervise --runtime-root R` in dedicated fake worlds. Check duplicate acquisition, stale owners, crash recovery, maintenance expiry, rollout change and bounded shutdown. Pair start/stop and watchdog races with `test-cross-root-owner.py`, `test-lifecycle-guard.py`, `test-lifecycle-revision.py` and `test-task-lifecycle-revocation.py`.

With fake services only, vary configured pins, listener owner, port contention and inaccessible identity. Check backoff and recovery with the parity-clock dependency fixture. Serve silent, error and healthy relay `GET /v1/models` responses and malformed, disabled and ready voice `GET /v1/health` responses. Track persisted login episodes across failed notification sends and restart. See [desktop observations](desktop-startup-and-guards.md).

## Gotchas

Running intent alone does not establish a healthy process. Do not add `--with-dependencies` to the broken-config proof. For the legacy launcher use `stop-bot.ps1 -RuntimeRoot R -Executable EXE -Confirm` on the synthetic runtime only. Verify batch forwarding, `external-path.ps1` CLI twin selection and the confirmed `lifecycle set stopped` audit. Never terminate an unidentified owner.
