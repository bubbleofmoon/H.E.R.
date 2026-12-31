# Offline script inventory

Paths below are relative to `scripts/` unless qualified. Each linked file specifies what the drive actually executes. Inventory entries alone confer no runtime coverage.

| Drive | Sources and fixtures |
| --- | --- |
| [Public guards](public-guards-and-gh-wrapper.md) | `scan-public.py`, `gh-public.py`, `gh-public.ps1`, `gh-public.sh` |
| [Repository checks](repo-checks-and-invariants.md) | `check-invariants.py`, `invariants-ratchet.json`, `check-repo.py` and the staged contract in the repository's `.githooks/pre-commit` |
| [Export and stripping](offline-data-and-stripping.md) | `snowluma_export.py`, `strip_history.py` |
| [Recall](memory-bench-and-recall.md) | `recall/README.md`, `recall/intent.py`, `recall/abstention.py`, `recall/checkpoints.py` `recall/intent.json`, `recall/abstention.json`, `recall/checkpoints.json`, `recall/cost.py`, `recall/reuse.py`, `recall/paired.py`, `recall/strategies.json` and `her-memory/src/bin/memory-bench.rs` |
| [Release packaging](release-packaging-offline.md) | `release_pipeline.py`, `release.ps1`, `ci/verify-release-build.py`, `tests/release-boundary.ps1` |
| [Slots, hooks and CI](build-slots-and-hooks.md) | `cargo-slot.ps1`, `cargo-slot.sh`, `codex-task.ps1`, `codex-task.sh`, `merge-check.py`, `lockfile-exceptions.py`, repository `.githooks/pre-push`, `ci/affected-targets.py`, `ci/ci_suite.py`, `ci/known-red.txt`, `ci/run-tests.py`, `ci/run-scans.py`, `ci/suite_receipt.py`, `ci/summarize-failed-run.py` |

## Related entry points

- CI inventory only. `ci/classify-changes.py` classifies Git changes. `ci/dispatch-windows-quick.py` dispatches batches and `ci-wait.py` polls runs. `ci/install-cargo-audit.py`, `ci/install-gitleaks.py` and `ci/install-node.py` download tools. Keep dispatch, polling and installation outside these drives.
- Route `fixture-paths.mjs`, `lifecycle/*` (all fixture helpers, observers, adapters and `test-*` scenarios), `ci/run-script-tests.py`, `production-move.ps1` and `production-cleanup.ps1` to `verify-her-release-desktop` for isolated lifecycle or rehearsal coverage. Never target a live installation.
- Route `voice/install-voice-helper.ps1` to `verify-her-voice` for offline resource and installation checks.
- The six drives select suites in `tests/` as documented below. Additional inventory outside those selections includes `test_gh_public.py`, `test_gh_public_py.py`, `test_checks_workflow.py`, `test_quick_workflow.py`, `test_dispatch_windows_quick.py`, `test_ci_wait.py`, `test_install_cargo_audit.py`, `test_install_gitleaks.py` and `test_lifecycle_layout.py`. The waiter suite starts a local server.

## Test selections under `tests/`

| Drive | Suite files |
| --- | --- |
| Guards | Direct CLI checks. The repository drive runs `test_scan_public.py`. |
| Repository | `test_check_invariants.py`, `test_check_repo.py`, `test_scan_public.py` |
| Data | `test_snowluma_export.py`, `test_strip_history.py` |
| Recall | `test_recall_abstention.py`, `test_recall_checkpoints.py`, `test_recall_cost.py`, `test_recall_intent.py`, `test_recall_paired.py`, `test_recall_reuse.py` |
| Release | `test_release_pipeline.py` includes the Windows boundary harness on Windows. |
| Slots and hooks | `test_cargo_slot.py`, `test_codex_task.py`, `test_merge_check.py`, `test_lockfile_exceptions.py`, `test_ci_suite.py`, `test_affected_targets.py`, `test_run_scans.py`, `test_summarize_failed_run.py`, `test_pre_push_hook.py`. See the feature page for filters. |

## Desktop handoff under `lifecycle/`

These files belong to `verify-her-release-desktop` and remain outside this helper.

| Scope | Files |
| --- | --- |
| Fixture infrastructure | `fixture_paths.py`, `fixture_process.py`, `fixture-paths.ps1`, `lifecycle-curl-adapter.cs`, `lifecycle-extra-chains.mjs`, `lifecycle-fake-resident.mjs`, `lifecycle-window-observer.ps1`, `production-move-fake.mjs`, `release_fixture.py`, `release-fixture-cleanup.ps1` |
| Build, restart, identity and fixtures | `test-candidate-build.py`, `test-console-restart.py`, `test-cross-root-owner.py`, `test-external-path.ps1`, `test-lifecycle-fake-resident.py`, `test-lifecycle-fixture.ps1`, `test-lifecycle-fixture-encoding.py`, `test-lifecycle-fixture-pinning.py`, `test-lifecycle-guard.py`, `test-lifecycle-revision.py`, `test-lifecycle-window-observer.py` |
| Rehearsals and release proofs | `test-production-cleanup.ps1`, `test-production-move.ps1`, `test-ps-count.ps1`, `test-release-chains.py`, `test-release-proof.py`, `test-release-timeout.py` |
| Session, start, stop, tasks and watchdog | `test-session-reset-cli.py`, `test-start-stop-race.py`, `test-stop-broken-config.py`, `test-stop-entry.py`, `test-stop-review.py`, `test-stop-task-gate-order.py`, `test-task-lifecycle-revocation.py`, `test-task-store-redirect.py`, `test-task-store-swap-race.py`, `test-watchdog-resume-race.py`, `test-watchdog-start-result.py` |
