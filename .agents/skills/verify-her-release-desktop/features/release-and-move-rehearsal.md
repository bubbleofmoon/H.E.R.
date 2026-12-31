# Release chains and maintenance rehearsal

## Sub-features

Exercise rehearsal boundaries, lifecycle script parsing, candidate startup, window observation, synthetic move and rollback, preservation, quarantine and interrupted cleanup recovery.

## How to get to it (user POV)

An operator previews inventory before changing a layout. Unsafe roots and conflicting selectors must stop the operation before any task, archive or data changes. During a full synthetic rehearsal, inspect blockers, verify preserved copies and compare the recovered layout to the initial inventory.

## Driving it with Windows fixtures and herupdate

Run `node $helper drive --state $state --feature release-and-move-rehearsal` on Windows. The helper copies both production scripts and their lifecycle test drivers into a fresh miniature tree. Windows PowerShell 5.1 runs `scripts/lifecycle/test-ps-count.ps1` on those copies and itself. Each maintenance script receives `-Mode Inventory -Rehearsal` with synthetic paths and task names. Selecting the temp directory itself must fail the strict descendant rule. Selecting its synthetic child must reject the pinned `HER_INSTALL_ROOT`. Require exit 1 and the exact guard for each case. Check the sentinel hash, empty install directory and absence of scheduler, archive, quarantine and inventory output.

Separate approved Windows fixture work may create temporary OS tasks. Use a clean offline profile with a fresh disposable TEMP, same-revision CLI, hidden processes and fake dependencies. In `scripts/lifecycle/` use these runners only on that profile.

- `test-lifecycle-fixture.ps1 -Candidate HER_EXE -NodePath NODE_EXE -FixtureRoot NEW_DIR` uses an isolated task, fake resident and window observer. Check early failure, hidden startup, process containment, fixture encoding and cleanup.
- `python test-release-proof.py CANDIDATE SUPPORT EVIDENCE [--fixture PATH] [--baseline] [--highest] [--timeout N]` records principal and chain observations. `--baseline` omits chain assertions. `python test-release-chains.py CANDIDATE SUPPORT EVIDENCE [--timeout N]` observes MCP, curl and digest separately. Review `test-release-timeout.py` for timeout 124 and launch failure 125.
- `test-production-move.ps1 -Candidate BIN_DIR -NodePath NODE_EXE -FixtureRoot NEW_DIR` owns fake residents and unique fixture tasks. Check Inventory, Move, OperatorFolders and Rollback, staged aborts and corrupt-copy refusal. Require `PASS production move rehearsal`.
- `test-production-cleanup.ps1 -FixtureRoot NEW_DIR -CliPath CLI_EXE` owns synthetic legacy entries. Check Inventory blockers, Quarantine, archive hashes, interruption after the bridge move and resumed Delete. Require `PASS production cleanup rehearsal` and verify retained memory and backups independently.

## Gotchas

Never use production mode, default targets, live tasks or actual data. Neither maintenance script implements `-WhatIf`. SelfTest bypasses initialization. Cleanup SelfTest expects legacy production name patterns and is incompatible with rehearsal task filtering. The automated drive deliberately exercises initialization refusals. The full runners manage their own selectors and create native fixture tasks, so keep them outside this helper's run. A synthetic rehearsal cannot establish real data migration.
