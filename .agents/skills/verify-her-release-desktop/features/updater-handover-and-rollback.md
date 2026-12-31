# Fixed updater and recovery

## Sub-features

`her/Cargo.toml` builds `herupdate` from `src/updater.rs`. It selects the install root before calling `handover::run_helper`. The fixed updater lives directly in the installation. Trust, link repair, trial, retirement, rollback and pruning have separate postconditions.

## How to get to it (user POV)

Approve a displayed version on the tray or System Updates in a separate signed fixture. Observe the old service until trial succeeds. A failed replacement should leave the known-good release usable and produce an alert.

## Driving it with Windows fixtures and herupdate

Run `node $helper drive --state $state --feature updater-handover-and-rollback`. Require exit 2 and the specific diagnostic for `--help`, `--auto --prune`, missing fixed updater and `--prune` from the wrong location. The helper copies the verified image to `I/herupdate.exe`. It supplies `--recover --target v1.0.0 --old-pid 0 --old-start 0 --old-exe IMAGE` there. Verify rejection before dispatch, unchanged bytes, no new links or release state, and removal of the temporary image.

For a full [signed installation](signed-release-and-deps.md), start with `her-cli release handover --runtime-root I/runtime --tag TAG` and bind `updaterPid` to its creation time and image. Observe the helper protocol `[--auto | --recover] --target TAG --old-pid PID --old-start STAMP --old-exe EXE`. The candidate CLI owns `release retire [--auto] --old-pid PID --old-start STAMP --old-exe EXE` and rollback uses `release retire-current --tag TAG`. Observe those internal commands only in the owned harness.

Check trial before switching current, post-switch health within two minutes and advancement of last-good. Compare actual junction targets and dependency PID/start/image. Repeat with failed trial, stale old identity, failed post-switch health, three unhealthy starts in ten minutes and interrupted link repair. Verify rollback, recorded alert, trust floor and protected links. On the signed fixture check `--prune` retains the newest three plus older current and last-good.

## Gotchas

There is no handover dry-run switch. Never supply a real owner tuple to this drive. Keep the test platform outside the installation and unset it for native proof. Record trial and rollback separately. Syntax failure proves neither.
