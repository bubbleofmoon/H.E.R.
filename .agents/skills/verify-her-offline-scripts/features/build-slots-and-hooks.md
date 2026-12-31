# Build slots, hooks and CI utilities

## Sub-features

Ticket validation, simulated Cargo and Codex receipts, merge preservation, lockfile exceptions, affected targets, CI classification, scan orchestration, failed-log summaries and pre-push refusal.

## How to get to it (user POV)

The shell slot takes a ticket, worktree, evidence directory, run name and Cargo arguments. PowerShell takes a single quoted `-Cargo` value. Task wrappers take a name, working directory and prompt file. For this verification use only their fake-tool tests. Inspect the CI suite with `python -I scripts/ci/run-scans.py --list` or summarize a synthetic log with `--log-file FILE`.

## Driving it with Node and offline CLI fixtures

```powershell
node $helper drive --state $state --feature build-slots-and-hooks
```

The helper stages tracked scripts and selected Rust inputs under scratch. It runs `test_merge_check.py`, `test_lockfile_exceptions.py`, `test_affected_targets.py`, `test_run_scans.py` and `test_summarize_failed_run.py`. Filtered suites are:

- `test_cargo_slot.py` covers unsafe tickets and the fake voice crate command on Windows.
- `test_codex_task.py` selects Windows usage or Bash receipts with fake tools.
- `test_ci_suite.py` selects known-red parsing, classification, shards, failure parsing and checkout receipts.
- `test_pre_push_hook.py` feeds a disposable ref to the hook and expects the missing-scanner refusal without a push.

## Gotchas

Windows requires both selected `test_cargo_slot.py` cases to pass with zero skips. A missing local C# compiler blocks the voice case. Only non-Windows runs may skip the suite. No Linux slot contention proof is claimed. Windows Codex cleanup cases use host orchestration directories and are excluded. Keep `lockfile-exceptions.py --write` inside fixtures. Live CI dispatch, remote logs, installers and real agent tasks are out of scope.
