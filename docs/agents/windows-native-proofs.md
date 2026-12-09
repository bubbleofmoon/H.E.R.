# Windows native proofs and elevated tests

Disclosed reference for Windows-specific native proofs, scheduler elevation, dependency-clock simulation, and `#67` move rehearsals.

## Throwaway `HER_INSTALL_ROOT` rehearsals & scheduled tasks

- Keep `HER_TASK_SCHEDULER_FILE` outside `HER_INSTALL_ROOT` (`FileScheduler` uses `check_development_path`), and set `backends.mcpRustBridge: true` when `watchdog` should start `--console-serve`.
- `scheduled_task`: `HER_TASK_SCHEDULER_FILE` for normal runs; elevated round trip uses GUID `HER-Test-*` without trigger.
- `supervisor_dependencies`: `--features parity-clock` + `HER_TEST_DEPENDENCY_CLOCK=1` (`data/lifecycle/dependency-clock`); VM_READ-denied fake models inaccessible process.

## Release proof & move runners

- Proof runners: `scripts/lifecycle/test-release-proof.py <candidate.exe> <support-root> <evidence-dir> [--highest]` (elevated AC3 `--highest` records `execution-context.json` + `artifacts/task-principal.json`; non-elevated exits 2) and `scripts/lifecycle/test-release-chains.py`; timeout tests `scripts/lifecycle/test-release-timeout.py` (124 timeout / 125 launch fail).
- Move rehearsal (#67): `scripts/lifecycle/test-production-move.ps1 -Candidate <dir> -NodePath <node.exe> -FixtureRoot <new %TEMP% dir>` (`HER-Test-67-<guid>` fixture tasks, ends `PASS production move rehearsal`).
- Cleanup rehearsal (#127): `scripts/lifecycle/test-production-cleanup.ps1 -FixtureRoot <new %TEMP% dir> [-CliPath <her-cli.exe>]` (`HER-Test-127-<guid>-*` fixture tasks, ends `PASS production cleanup rehearsal`).

## Elevated tests (`HER-Elevated-Test`)

- Task `HER-Elevated-Test` runs `C:/ProgramData/HER-Elevated/run.ps1` (source `C:/her-orch/elevated/run.ps1`): write `C:/her-orch/elevated/request.json` (`{"id","ticket","test"}` or `{"id","selftest":true}`), run `schtasks /run /tn HER-Elevated-Test`, read `C:/her-orch/elevated/results/<id>/` (`exit.txt`, `test.*`). Runs only `--bin her` `native_tests`/`elevated_tests` with `HER_INSTALL_ROOT` isolated inside result dir.
