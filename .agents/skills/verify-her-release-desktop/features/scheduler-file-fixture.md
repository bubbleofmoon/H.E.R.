# Scheduler file fixture

## Sub-features

The single HER logon definition has an installer principal, logon trigger, hidden elevated action, working directory, multiple-instance policy and restart settings. `her/src/scheduled_task.rs` selects FileScheduler whenever `HER_TASK_SCHEDULER_FILE` is present.

## How to get to it (user POV)

The installer registers the supervisor for logon. An operator reads the task and compares it with the current installation after moving or repairing a release. A stale definition should be visible before reinstalling.

## Driving it with Windows fixtures and herupdate

Run `node $helper drive --state $state --feature scheduler-file-fixture`. The helper keeps the XML file directly under scratch, outside the installation. Only in this pinned environment, `her-cli install` emits `task`, `userId`, `command`, `arguments` and `workingDirectory`. Compare those fields to the on-disk XML and inspect `scheduled-task read` JSON for the same XML. The action targets `current/her.exe supervise --runtime-root "I/runtime" --install-root "I"` from `current`.

`scheduled-task compare` must first report `matches: true`. Change only Hidden in the disposable XML. Require exit 3, a definition difference and unchanged edited bytes. Run `scheduled-task remove` twice, require `removed: true` each time and verify absence both on disk and in readback. Retain the XML digest only.

## Gotchas

Never invoke these actions with the scheduler variable unset. That selects the native scheduler. `--install-root I` is an alternative to the environment selector, and combining them is an error. An XML decoding error also exits 3. Check the comparison reason. A SID string in XML cannot establish actual logon or elevation. See [native evidence](elevated-acl-and-native-gaps.md).
